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
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ProviderStatus, ProviderType,
};
use nmd_storage::provider::{
    AcpProviderOptions, AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions,
    CustomModelEntry, DshProviderOptions, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy,
    PromptCacheTtl, ProviderApiConfig, ProviderConfig, ProviderEnvVar, ProviderModelSettings,
    ProviderOptions, ThoughtLevelOption,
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
use crate::claude::normalize::ClaudeModelDescriptor;
use crate::runtime::default_builtin_providers;
use crate::thought_level_memory::ModelThoughtLevelMemory;

type EnvExpect<'a> = &'a [(&'a str, Option<&'a str>)];

type EffortExpect<'a> = (&'a str, Option<&'a [&'a str]>);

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

fn api_cfg(endpoint: &str, key: &str) -> ProviderApiConfig {
    ProviderApiConfig::with_plaintext_key(endpoint, key)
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

fn thought_spec(
    supported: ModelThoughtLevelsPolicy,
    default_level: Option<&str>,
) -> ModelThoughtLevelSpec {
    ModelThoughtLevelSpec {
        supported,
        default_level: default_level.map(str::to_string),
    }
}

fn custom_levels(levels: &[(&str, Option<&str>)]) -> ModelThoughtLevelsPolicy {
    ModelThoughtLevelsPolicy::Custom {
        levels: levels
            .iter()
            .map(|&(value, label)| ThoughtLevelOption {
                value: value.to_string(),
                label: label.map(str::to_string),
                description: None,
            })
            .collect(),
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

    let effective = resolve_effective_provider_env(&provider, &provider_secrets, &global_env);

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
    apply_driver_dir_env(&mut merged_env, &provider.options);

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
                "--allow-dangerously-skip-permissions",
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
                "--allow-dangerously-skip-permissions",
                "--verbose",
            ],
            &["env -u", "sk-ant-999"],
        ),
    ];

    let mut previews = BTreeMap::new();

    for (is_windows, required, forbidden) in preview_cases {
        let preview = build_command_preview_for_platform(&provider, &global_redacted, is_windows);

        for needle in required {
            assert!(
                preview.contains(needle),
                "win={is_windows} missing {needle}"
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
        build_command_preview(&provider, &global_redacted),
        previews[&cfg!(windows)]
    );
}

#[test]
fn runtime_equality_ignores_presentation_fields() {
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
        select_opt(
            "thought_level",
            "Effort",
            "high",
            &[("low", "Low"), ("high", "High")],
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

    assert_eq!(
        verify_provider_draft(&disabled, &empty_secrets, &[], false)
            .await
            .status,
        ProviderStatus::Disabled
    );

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
        let built =
            build_prestart_config_options(&claude, &discovered, None, saved_mode, None, None);
        assert_eq!(find_opt(&built, "mode").current_value, expected_mode);
    }

    // Queue mode + effort, then switch model: stale effort must clear and choices refresh.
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
    let mut native_acp_opt = select_opt(
        "reasoning_effort",
        "Reasoning",
        "medium",
        &[("low", "Low"), ("medium", "Medium")],
    );
    native_acp_opt.category = Some("thought_level".to_string());

    let settings = ProviderModelSettings {
        default_thought_level: Some("medium".to_string()),
        model_thought_specs: BTreeMap::from([
            (
                "model-custom".to_string(),
                thought_spec(
                    custom_levels(&[("minimal", None), ("turbo_budget", Some("Turbo"))]),
                    Some("turbo_budget"),
                ),
            ),
            (
                "model-disabled".to_string(),
                thought_spec(ModelThoughtLevelsPolicy::Disabled, None),
            ),
            (
                "model-inherit".to_string(),
                thought_spec(ModelThoughtLevelsPolicy::Inherit, Some("low")),
            ),
        ]),
        ..ProviderModelSettings::default()
    };

    type ThoughtCase<'a> = (
        &'a str,
        Option<&'a str>,
        Option<(&'a str, &'a str, &'a [&'a str])>,
    );

    let cases: [ThoughtCase<'_>; 3] = [
        (
            "model-custom",
            None,
            Some(("reasoning_effort", "turbo_budget", &["Minimal", "Turbo"])),
        ),
        ("model-disabled", Some("low"), None),
        (
            "model-inherit",
            None,
            Some(("reasoning_effort", "low", &["Low", "Medium"])),
        ),
    ];

    for (model_id, saved, expected) in cases {
        let resolved = resolve_effective_thought_option(
            model_id,
            Some(&native_acp_opt),
            &[],
            Some(&settings),
            saved,
        );

        match (resolved, expected) {
            (Some(opt), Some((exp_id, exp_cur, exp_names))) => {
                assert_eq!(opt.id, exp_id);
                assert_eq!(opt.current_value, exp_cur);
                let names: Vec<&str> = opt.options.iter().map(|c| c.name.as_str()).collect();
                assert_eq!(names, exp_names);
            }
            (None, None) => {}
            (got, want) => panic!("{model_id}: got {got:?}, want {want:?}"),
        }
    }

    let mut provider = sample_claude_provider();
    provider.models = Some(settings);

    let curated = apply_provider_model_curation(
        vec![
            select_opt(
                "model",
                "Model",
                "model-disabled",
                &[("model-disabled", "Disabled Model")],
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
            thought_spec(ModelThoughtLevelsPolicy::Inherit, Some("xhigh")),
        )]),
        ..ProviderModelSettings::default()
    });

    let mode_opt = default_mode_option_for_provider(&antigravity);
    assert_eq!(mode_opt.current_value, "auto");
    assert_eq!(
        opt_values(&mode_opt),
        ["auto", "default", "accept-edits", "plan", "full-access"]
    );

    let mut agy_legacy_ask = antigravity.clone();
    agy_legacy_ask.models.as_mut().unwrap().default_mode = Some("ask".to_string());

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

    for (provider, expected_mode) in [
        (&antigravity, Some("auto")),
        (&agy_legacy_ask, Some("default")),
        (&generic_acp, None),
    ] {
        assert_eq!(
            resolve_provider_default_mode(provider).as_deref(),
            expected_mode
        );
    }

    let live_template = vec![
        select_opt(
            "mode",
            "Mode",
            "default",
            &[
                ("default", "Default"),
                ("accept-edits", "Accept edits"),
                ("auto", "Auto"),
                ("plan", "Plan"),
            ],
        ),
        select_opt(
            "model",
            "Model",
            "gemini-4-neon",
            &[
                ("gemini-4-carbon", "Gemini 4 Carbon"),
                ("gemini-4-neon", "Gemini 4 Neon"),
            ],
        ),
        select_opt(
            "thought_level",
            "Thinking Level",
            "high",
            &[("high", "High"), ("xhigh", "Extra")],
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

    assert_opt_currents(
        &prestart,
        &[
            ("mode", "auto"),
            ("model", "gemini-4-neon"),
            ("thought_level", "xhigh"),
        ],
    );
}

#[test]
fn build_acp_preset_provider_config_validates_presets() {
    let gemini = build_acp_preset_provider_config("gemini-cli", 4).expect("gemini preset");
    assert_eq!(gemini.name, "Gemini CLI");
    assert_eq!(gemini.icon, "gemini-cli");
    assert!(gemini.enabled && !gemini.is_builtin);
    assert_eq!(gemini.sort_order, 4);

    match &gemini.options {
        ProviderOptions::Acp(opts) => {
            assert_eq!(opts.preset.as_deref(), Some("gemini-cli"));
            assert_eq!(opts.command, "gemini");
            assert_eq!(opts.args, ["--acp"]);
        }
        other => panic!("expected ACP options, got {other:?}"),
    }

    for invalid in ["custom", "nonexistent"] {
        assert!(build_acp_preset_provider_config(invalid, 5).is_none());
    }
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

    if let Some(claude) = providers.iter_mut().find(|p| p.id.as_str() == "claude") {
        claude.enabled = false;
    }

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

    let npx_state = OnboardingDetectState::AvailableViaPackageRunner {
        runner: "npx".to_string(),
    };

    for (id, expected_state, expected_ver, expected_enabled) in [
        (
            "claude",
            OnboardingDetectState::Installed,
            Some("1.4.2"),
            Some(Some(false)),
        ),
        ("antigravity", OnboardingDetectState::NotFound, None, None),
        ("dsh", npx_state, None, None),
    ] {
        let candidate = candidates
            .iter()
            .find(|c| c.existing_provider_id.as_ref().map(|p| p.as_str()) == Some(id))
            .unwrap_or_else(|| panic!("missing candidate {id}"));
        assert_eq!(candidate.detect_state, expected_state);

        if let Some(ver) = expected_ver {
            assert_eq!(candidate.version.as_deref(), Some(ver));
        }
        if let Some(enabled) = expected_enabled {
            assert_eq!(candidate.currently_enabled, enabled);
        }
    }

    for (preset_id, existing_id, expected_ver) in [
        ("gemini-cli", None, Some("0.3.1")),
        ("opencode", Some(&existing_opencode.id), None),
    ] {
        let matches: Vec<_> = candidates
            .iter()
            .filter(|c| c.acp_preset_id == Some(preset_id))
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].existing_provider_id.as_ref(), existing_id);
        assert_eq!(matches[0].detect_state, OnboardingDetectState::Installed);

        if let Some(ver) = expected_ver {
            assert_eq!(matches[0].version.as_deref(), Some(ver));
        }
    }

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

    let mut claude = sample_claude_provider();
    claude
        .options
        .set_custom_api(Some(api_cfg("https://claude-gw.example", "sk-ant-gw")));
    let claude_secrets = ResolvedProviderSecrets::from_unsaved_provider(&claude);

    let dsh = test_provider(
        "dsh-custom",
        "DeepSeek",
        "deepseek",
        false,
        3,
        ProviderOptions::Dsh(DshProviderOptions {
            allow_bypass_permissions: true,
            custom_api: Some(api_cfg("https://ds-gw.example", "sk-ds-gw")),
            ..Default::default()
        }),
    );
    let dsh_secrets = ResolvedProviderSecrets::from_unsaved_provider(&dsh);

    let env_cases: [(
        &ProviderConfig,
        &ResolvedProviderSecrets,
        EnvExpect<'_>,
        Option<&str>,
    ); 3] = [
        (
            &codex,
            &codex_secrets,
            &[
                ("OPENAI_BASE_URL", Some("https://codex-gw.example/v1")),
                ("OPENAI_API_KEY", Some("sk-codex-gw")),
            ],
            Some("OPENAI_API_KEY"),
        ),
        (
            &claude,
            &claude_secrets,
            &[
                ("ANTHROPIC_BASE_URL", Some("https://claude-gw.example")),
                ("ANTHROPIC_API_KEY", Some("sk-ant-gw")),
            ],
            None,
        ),
        (
            &dsh,
            &dsh_secrets,
            &[
                ("DSH_BASE_URL", Some("https://ds-gw.example")),
                ("DEEPSEEK_API_KEY", Some("sk-ds-gw")),
            ],
            None,
        ),
    ];

    for (provider, secrets, expected, not_unset) in env_cases {
        let resolved = resolve_effective_provider_env(provider, secrets, &[]);
        assert_env_map(&resolved.overrides, expected);
        if let Some(key) = not_unset {
            assert!(!resolved.unset_env.iter().any(|k| k == key));
        }
    }

    let agy_opts = ProviderOptions::Antigravity(AntigravityProviderOptions {
        allow_bypass_permissions: true,
        custom_api: Some(api_cfg("https://agy-gw.example", "sk-agy")),
        ..Default::default()
    });

    assert_eq!(
        resolve_provider_command(&agy_opts).1,
        ["acp", "--cloud_code_endpoint", "https://agy-gw.example"]
    );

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
fn pending_options_startup_model_injection_preserves_queued_thought_level() {
    let mut pending = PendingChatOptions::default();
    pending.set_config_option("thought_level".to_string(), "xhigh".to_string());
    assert!(pending.set_startup_model_if_absent("gpt-5.4".to_string()));
    let expected = vec![
        ("model".to_string(), "gpt-5.4".to_string()),
        ("thought_level".to_string(), "xhigh".to_string()),
    ];
    assert_eq!(pending.ordered_config_options(), expected);
    assert!(!pending.set_startup_model_if_absent("gpt-5.3-codex".to_string()));
    assert_eq!(pending.ordered_config_options(), expected);
}

#[test]
fn provider_has_custom_endpoint_checks_custom_api_env_and_antigravity_args() {
    let mut disabled = env_var("1", "ANTHROPIC_BASE_URL", "https://env-proxy.example.com");
    disabled.enabled = false;
    let blank = env_var("2", "ANTHROPIC_BASE_URL", "   ");
    let active = env_var("3", "ANTHROPIC_BASE_URL", "https://env-proxy.example.com");
    let unset = env_unset("4", "ANTHROPIC_BASE_URL");

    let claude_case = |api: Option<ProviderApiConfig>, env: &[ProviderEnvVar]| {
        let mut cfg = sample_claude_provider();
        cfg.options.set_custom_api(api);
        cfg.env = env.to_vec();
        cfg
    };

    let builtins = default_builtin_providers();

    let codex_base = builtins
        .iter()
        .find(|p| matches!(p.options, ProviderOptions::Codex(_)))
        .expect("codex builtin")
        .clone();
    let mut codex_env = codex_base.clone();

    codex_env.env.push(env_var(
        "c1",
        "OPENAI_BASE_URL",
        "https://codex-proxy.example/v1",
    ));

    let agy_base = builtins
        .iter()
        .find(|p| matches!(p.options, ProviderOptions::Antigravity(_)))
        .expect("antigravity builtin")
        .clone();

    let agy_args = |args: &[&str]| {
        let mut cfg = agy_base.clone();
        if let ProviderOptions::Antigravity(ref mut opts) = cfg.options {
            opts.extra_args = args.iter().map(|s| (*s).to_string()).collect();
        }
        cfg
    };

    let env_disabled = [disabled, blank];
    let env_active = [env_disabled[0].clone(), env_disabled[1].clone(), active];

    let env_unset_all = [
        env_active[0].clone(),
        env_active[1].clone(),
        env_active[2].clone(),
        unset,
    ];

    let env_redacted_only = [env_redacted("5", "ANTHROPIC_BASE_URL")];

    for (label, cfg, expected) in [
        ("claude default", claude_case(None, &[]), false),
        (
            "claude key only",
            claude_case(Some(api_cfg("   ", "sk-ant-key")), &[]),
            false,
        ),
        (
            "claude endpoint only",
            claude_case(Some(api_cfg("https://proxy.example.com", "")), &[]),
            true,
        ),
        (
            "claude disabled + blank env",
            claude_case(None, &env_disabled),
            false,
        ),
        ("claude active env", claude_case(None, &env_active), true),
        ("claude unset env", claude_case(None, &env_unset_all), false),
        (
            "claude redacted custom_api overrides unset env",
            claude_case(
                Some(ProviderApiConfig::redacted(
                    "https://override.example.com",
                    false,
                )),
                &env_unset_all,
            ),
            true,
        ),
        (
            "claude redacted env",
            claude_case(None, &env_redacted_only),
            true,
        ),
        ("codex default", codex_base, false),
        ("codex OPENAI_BASE_URL env", codex_env, true),
        ("antigravity default", agy_base.clone(), false),
        ("antigravity unrelated arg", agy_args(&["--verbose"]), false),
        (
            "antigravity endpoint arg",
            agy_args(&["--cloud-code-endpoint=https://agy-proxy.example"]),
            true,
        ),
    ] {
        assert_eq!(provider_has_custom_endpoint(&cfg), expected, "{label}");
    }
}

#[test]
fn custom_endpoint_live_curation_uses_discovered_models_and_strict_thought_levels() {
    let codex_custom = test_provider(
        "codex-custom",
        "Codex Proxy",
        "codex",
        false,
        1,
        ProviderOptions::Codex(CodexProviderOptions {
            custom_api: Some(api_cfg("https://proxy.example/v1", "sk-test")),
            ..Default::default()
        }),
    );
    let mut codex_with_manual = codex_custom.clone();

    codex_with_manual.models = Some(ProviderModelSettings {
        model_thought_specs: BTreeMap::from([(
            "deepseek-chat".to_string(),
            thought_spec(custom_levels(&[("high", None)]), Some("high")),
        )]),
        ..Default::default()
    });

    let dsh_custom = test_provider(
        "dsh-custom",
        "DSH Custom",
        "deepseek",
        false,
        2,
        ProviderOptions::Dsh(DshProviderOptions {
            custom_api: Some(api_cfg("https://ds.example/v1", "sk-ds")),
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

    type CurationCase<'a> = (
        &'a str,
        &'a ProviderConfig,
        Vec<ChatConfigOption>,
        &'a str,
        Option<&'a [&'a str]>,
        Option<EffortExpect<'a>>,
    );

    let cli_model = &[("gpt-5-codex", "GPT-5 Codex")][..];

    let cases: [CurationCase<'_>; 4] = [
        (
            "no effort on custom endpoint",
            &codex_custom,
            vec![
                select_opt("model", "Model", "deepseek-chat", cli_model),
                select_opt(
                    "thought_level",
                    "Effort",
                    "medium",
                    &[("low", "Low"), ("medium", "Medium"), ("high", "High")],
                ),
            ],
            "deepseek-chat",
            Some(&["deepseek-chat", "deepseek-reasoner"]),
            None,
        ),
        (
            "endpoint effort on reasoner",
            &codex_custom,
            vec![
                select_opt("model", "Model", "deepseek-reasoner", cli_model),
                select_opt(
                    "thought_level",
                    "Effort",
                    "medium",
                    &[("minimal", "Minimal"), ("medium", "Medium")],
                ),
            ],
            "deepseek-reasoner",
            None,
            Some(("high", Some(&["low", "high"]))),
        ),
        (
            "manual custom thought policy",
            &codex_with_manual,
            vec![select_opt("model", "Model", "deepseek-chat", &[])],
            "deepseek-chat",
            None,
            Some(("high", None)),
        ),
        (
            "dsh strips niumadev-custom prefix",
            &dsh_custom,
            vec![select_opt(
                "model",
                "Model",
                "niumadev-custom/deepseek-reasoner",
                &[],
            )],
            "deepseek-reasoner",
            None,
            Some(("high", None)),
        ),
    ];

    for (label, provider, raw_opts, exp_model, exp_models, exp_effort) in cases {
        let curated = apply_provider_model_curation(raw_opts, provider, &discovered);
        let m_opt = find_opt(&curated, "model");
        assert_eq!(m_opt.current_value, exp_model, "{label}");

        if let Some(models) = exp_models {
            assert_eq!(opt_values(m_opt), models, "{label}");
        }

        match (
            curated.iter().find(|opt| opt.is_thought_level()),
            exp_effort,
        ) {
            (Some(opt), Some((exp_cur, exp_vals))) => {
                assert_eq!(opt.current_value, exp_cur, "{label}");
                if let Some(vals) = exp_vals {
                    assert_eq!(opt_values(opt), vals, "{label}");
                }
            }
            (None, None) => {}
            (got, want) => panic!("{label}: effort got {got:?}, want {want:?}"),
        }
    }

    let mut dsh_custom_edited = dsh_custom.clone();
    dsh_custom_edited.models = Some(ProviderModelSettings {
        default_model: Some("deepseek-reasoner".to_string()),
        ..Default::default()
    });
    assert!(!is_provider_runtime_equal(&dsh_custom, &dsh_custom_edited));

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
