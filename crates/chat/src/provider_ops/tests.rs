use std::collections::BTreeMap;

use nmd_agent_core::harness::{
    CustomApiEnvSpec, Harness, HarnessDescriptor, HarnessUiSpec, MockHarness,
};
use nmd_agent_core::provider_env::{
    build_command_preview_for_platform_with_harness, parse_shell_args_for_platform,
};
use nmd_base::id::ProviderId;
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ProviderApiProtocol,
    ProviderType,
};
use nmd_storage::provider::{
    CustomModelEntry, HarnessOptions, ProviderAuthGuidanceTemplate, ProviderConfig,
    ProviderDirFieldSpec, ProviderEnvVar, ProviderModelSettings,
};
use nmd_storage::secret_cipher::{ResolvedEnvVar, ResolvedProviderSecrets};

#[cfg(windows)]
use super::apply_env_overrides_and_unsets;
use super::{
    PendingChatOptions, apply_pending_option_overlay, apply_resolved_env,
    build_command_preview_with_harness, build_prestart_config_options_with_ops,
    is_sensitive_env_name, parse_dotenv, parse_shell_args, resolve_effective_provider_env_with_ops,
};
use crate::thought_level_memory::ModelThoughtLevelMemory;

type EnvExpect<'a> = &'a [(&'a str, Option<&'a str>)];

const MOCK_CLAUDE_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    ty: ProviderType::Claude,
    id_prefix: "claude",
    display_name: "Claude Code",
    profile_default_name: "Claude Profile",
    default_icon: "claudecode",
    default_accent_color: "#d97706",
    default_command_hint: "claude",
    builtin_default_profile: None,
    ui: HarnessUiSpec::native(
        Some(ProviderDirFieldSpec {
            env_var: "CLAUDE_CONFIG_DIR",
            i18n_label_key: "providers_page.claude_config_dir",
        }),
        &[],
    ),
    auth_guidance: ProviderAuthGuidanceTemplate {
        default_binary: Some("claude"),
        login_subcommand: Some("auth login"),
        api_key_env_var: Some("ANTHROPIC_API_KEY"),
        custom_hint_i18n_key: None,
    },
    quick_env_presets: &[],
    silent_probe_env: &[],
    instruction_shims: &[],
};

fn mock_claude_harness() -> MockHarness {
    MockHarness::new(ProviderType::Claude)
        .with_descriptor(&MOCK_CLAUDE_DESCRIPTOR)
        .with_custom_api_spec(CustomApiEnvSpec {
            endpoint_env: Some("ANTHROPIC_BASE_URL"),
            api_key_env: Some("ANTHROPIC_API_KEY"),
            extra_endpoint_envs: &[],
            extra_api_key_envs: &[],
            bearer_token_envs: &["ANTHROPIC_AUTH_TOKEN"],
            cloud_backend_envs: &[],
            endpoint_placeholder: "https://api.anthropic.com",
            endpoint_target: None,
            default_protocol: ProviderApiProtocol::Anthropic,
        })
}

fn test_provider(
    id: &str,
    name: &str,
    icon: &str,
    is_builtin: bool,
    sort_order: u32,
    options: HarnessOptions,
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
        HarnessOptions {
            config_dir: "/tmp/claude-cfg".to_string(),
            args: vec!["--verbose".to_string()],
            ..HarnessOptions::default_for(ProviderType::Claude)
        },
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

fn select_opt(id: &str, name: &str, current: &str, choices: &[(&str, &str)]) -> ChatConfigOption {
    ChatConfigOption::select(
        id,
        name,
        current,
        choices
            .iter()
            .map(|&(val, label)| ConfigSelectOption::new(val, label))
            .collect(),
    )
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

fn assert_env_map(map: &BTreeMap<String, String>, expected: EnvExpect<'_>) {
    for &(key, val) in expected {
        assert_eq!(map.get(key).map(String::as_str), val, "env key {key}");
    }
}

fn assert_opt_currents(opts: &[ChatConfigOption], expected: &[(&str, &str)]) {
    for &(id, value) in expected {
        assert_eq!(find_opt(opts, id).current_value, value, "option {id}");
    }
}

#[test]
fn shell_args_and_dotenv_parsing_handle_quotes_comments_and_exports() {
    assert_eq!(
        parse_shell_args("--flag \"hello world\" 'single quoted' --dir=/a\\ b"),
        ["--flag", "hello world", "single quoted", "--dir=/a b"]
    );

    let platform_cases: [(&str, bool, &[&str]); 2] = [
        (
            r#"C:\Tools\agy --config C:\Users\alice\cfg \\server\share\bin --dir=/a\ b"#,
            true,
            &[
                r"C:\Tools\agy",
                "--config",
                r"C:\Users\alice\cfg",
                r"\\server\share\bin",
                "--dir=/a b",
            ],
        ),
        (
            r"echo a\\b --dir=/a\ b",
            false,
            &["echo", r"a\b", "--dir=/a b"],
        ),
    ];

    for (raw, is_windows, expected) in platform_cases {
        assert_eq!(parse_shell_args_for_platform(raw, is_windows), expected);
    }

    let dotenv = r#"
        # comment
        export OPENAI_API_KEY="sk-test-123"
        HTTP_PROXY=http://127.0.0.1:7890 # trailing comment
        SINGLE='a # not comment'
        123BAD=skip
        EMPTY_VAL=
    "#;
    let parsed = parse_dotenv(dotenv);
    let pairs: Vec<(&str, &str)> = parsed
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    assert_eq!(
        pairs,
        [
            ("OPENAI_API_KEY", "sk-test-123"),
            ("HTTP_PROXY", "http://127.0.0.1:7890"),
            ("SINGLE", "a # not comment"),
            ("EMPTY_VAL", ""),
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
fn effective_env_merges_global_provider_secrets_unset_and_dir_field() {
    let harness = mock_claude_harness();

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
        ..Default::default()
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

    let effective = resolve_effective_provider_env_with_ops(
        &provider,
        harness.config_ops(),
        &provider_secrets,
        &global_env,
    );

    assert_env_map(
        &effective.overrides,
        &[
            ("HTTP_PROXY", Some("http://provider:9090")),
            ("SHARED_TOKEN", Some("global-secret")),
            ("ANTHROPIC_API_KEY", Some("sk-ant-999")),
            ("CLAUDE_CONFIG_DIR", None),
            ("DROP_ME", None),
        ],
    );

    assert_eq!(effective.unset_env, ["DROP_ME"]);

    let mut merged_env = BTreeMap::from([("DROP_ME".to_string(), "from-shell".to_string())]);
    apply_resolved_env(&mut merged_env, &effective);
    harness
        .config_ops()
        .apply_dir_env(&mut merged_env, &provider.options);

    assert_env_map(
        &merged_env,
        &[
            ("DROP_ME", None),
            ("CLAUDE_CONFIG_DIR", Some("/tmp/claude-cfg")),
        ],
    );

    let preview_cases: [(bool, &[&str], &[&str]); 2] = [
        (
            false,
            &[
                "env -u DROP_ME",
                "ANTHROPIC_API_KEY=***",
                "SHARED_TOKEN=***",
                "CLAUDE_CONFIG_DIR=/tmp/claude-cfg",
                "--verbose",
            ],
            &["sk-ant-999"],
        ),
        (
            true,
            &[
                "Remove-Item Env:DROP_ME",
                "$env:ANTHROPIC_API_KEY=***",
                "$env:SHARED_TOKEN=***",
                "$env:CLAUDE_CONFIG_DIR=/tmp/claude-cfg",
                "--verbose",
            ],
            &["env -u", "sk-ant-999"],
        ),
    ];

    let mut previews = BTreeMap::new();

    for (is_windows, required, forbidden) in preview_cases {
        let preview = build_command_preview_for_platform_with_harness(
            &harness,
            &provider,
            &global_redacted,
            is_windows,
        );

        for needle in required {
            assert!(
                preview.contains(needle),
                "win={is_windows} missing {needle} in {preview}"
            );
        }

        for needle in forbidden {
            assert!(
                !preview.contains(needle),
                "win={is_windows} leaked {needle}"
            );
        }

        previews.insert(is_windows, preview);
    }

    assert_eq!(
        build_command_preview_with_harness(&harness, &provider, &global_redacted),
        previews[&cfg!(windows)]
    );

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

        assert_env_map(
            &base,
            &[
                ("openai_base_url", None),
                ("http_proxy", None),
                ("OPENAI_BASE_URL", Some("https://new.example/v1")),
            ],
        );
    }
}

#[test]
fn prestart_config_options_apply_mode_bypass_model_curation_and_pending_overlay() {
    let harness = mock_claude_harness();
    let mut claude = sample_claude_provider();
    claude.options.allow_bypass_permissions = false;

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

    let template = vec![select_opt(
        "mode",
        "Mode",
        "auto",
        &[("auto", "Auto"), ("plan", "Plan")],
    )];

    let opts = build_prestart_config_options_with_ops(
        &claude,
        &discovered,
        Some(&template),
        None,
        None,
        None,
        harness.config_ops(),
    );

    assert!(
        opt_values(find_opt(&opts, "mode")).contains(&"full-access"),
        "full-access must always be available in the permission selector"
    );

    assert_opt_currents(
        &opts,
        &[
            ("mode", "auto"),
            ("model", "claude-opus-4"),
            ("thought_level", "max"),
        ],
    );

    assert_eq!(
        opt_values(find_opt(&opts, "model")),
        ["claude-opus-4", "claude-sonnet-4", "custom-model"]
    );

    claude.models.as_mut().unwrap().default_mode = Some("full-access".to_string());

    for (saved_mode, expected_mode) in [(None, "full-access"), (Some("plan"), "plan")] {
        let built = build_prestart_config_options_with_ops(
            &claude,
            &discovered,
            Some(&template),
            saved_mode,
            None,
            None,
            harness.config_ops(),
        );
        assert_eq!(find_opt(&built, "mode").current_value, expected_mode);
    }

    let mut pending = PendingChatOptions::default();
    pending.set_mode("plan".to_string());
    pending.set_config_option("thought_level".to_string(), "max".to_string());
    pending.set_config_option("model".to_string(), "claude-sonnet-4".to_string());
    assert_eq!(
        pending.ordered_config_options(),
        [("model".to_string(), "claude-sonnet-4".to_string())]
    );
    pending.set_config_option("thought_level".to_string(), "low".to_string());

    assert_eq!(
        pending.ordered_config_options(),
        [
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

    assert_opt_currents(
        &overlaid,
        &[
            ("mode", "plan"),
            ("model", "claude-sonnet-4"),
            ("thought_level", "low"),
        ],
    );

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
}
