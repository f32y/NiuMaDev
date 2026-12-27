//! End-to-end provider configuration, launch preview, auth guidance, and option curation tests
//! exercising all five built-in harnesses through [`HarnessRegistry`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nmd_agent_backends::builtin_registry;
use nmd_agent_core::harness::{HarnessRegistryInit, resolve_provider_home_dir_with_env};
use nmd_agent_core::provider_env::{
    apply_provider_model_curation_with_ops, build_command_preview_for_platform_with_harness,
    build_prestart_config_options_with_ops, provider_has_custom_endpoint_with_ops,
    resolve_effective_provider_env_with_ops, resolve_provider_default_mode_with_ops,
};
use nmd_base::id::ProviderId;
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::{
    DiscoveredProviderModel, HarnessType, ModelOptionChoice, ModelOptionDescriptor,
};
use nmd_storage::provider::{
    HarnessOptions, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, ProviderApiConfig,
    ProviderConfig, ProviderEnvVar, ProviderModelSettings, ThoughtLevelOption,
};
use nmd_storage::secret_cipher::ResolvedProviderSecrets;

type EnvExpect<'a> = &'a [(&'a str, Option<&'a str>)];

type EffortExpect<'a> = (&'a str, Option<&'a [&'a str]>);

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

fn env_var(id: &str, name: &str, value: &str, unset: Option<bool>) -> ProviderEnvVar {
    ProviderEnvVar {
        id: id.to_string(),
        name: name.to_string(),
        value: value.to_string(),
        enabled: true,
        sensitive: false,
        unset,
        redacted: None,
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

#[test]
fn builtin_registry_covers_every_harness_metadata_and_capabilities() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    assert_eq!(harnesses.all().len(), HarnessType::COUNT);

    for harness in harnesses.all() {
        let ty = harness.ty();
        assert_eq!(harnesses.get(ty).expect("registered").ty(), ty);
        let desc = harness.descriptor();
        assert_eq!(desc.ty, ty);
        assert!(!desc.display_name.is_empty());
        assert!(!desc.default_icon.is_empty());
        let default_opts = harness.default_options(None);
        assert_eq!(default_opts.ty(), ty);
        assert!(harness.config_ops().default_mode_option().is_mode());
    }

    assert!(
        harnesses
            .get(HarnessType::Antigravity)
            .unwrap()
            .capabilities()
            .requires_cwd_match
    );
    assert!(
        harnesses
            .get(HarnessType::Claude)
            .unwrap()
            .capabilities()
            .requires_cwd_match
    );
    assert!(
        !harnesses
            .get(HarnessType::Codex)
            .unwrap()
            .capabilities()
            .requires_cwd_match
    );
    assert!(
        !harnesses
            .get(HarnessType::Dsh)
            .unwrap()
            .capabilities()
            .requires_cwd_match
    );
    assert!(
        !harnesses
            .get(HarnessType::Acp)
            .unwrap()
            .capabilities()
            .requires_cwd_match
    );

    let codex_caps = harnesses.get(HarnessType::Codex).unwrap().capabilities();
    assert!(codex_caps.supports_slash_skill_merge);
    assert_eq!(codex_caps.skill_trigger_prefix, '$');

    let claude_caps = harnesses.get(HarnessType::Claude).unwrap().capabilities();
    assert!(!claude_caps.supports_slash_skill_merge);
    assert_eq!(claude_caps.skill_trigger_prefix, '/');
}

#[test]
fn auth_required_guidance_covers_all_providers() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let builtins = harnesses.default_builtin_providers();

    let find_builtin = |ty: HarnessType| {
        builtins
            .iter()
            .find(|p| p.ty() == ty)
            .expect("builtin provider")
            .clone()
    };

    let claude = find_builtin(HarnessType::Claude);
    let claude_guidance = harnesses.resolve_auth_guidance(Some(&claude), Some(HarnessType::Claude));
    assert_eq!(claude_guidance.provider_name, "Claude Code");
    assert_eq!(
        claude_guidance.login_command.as_deref(),
        Some("claude auth login")
    );
    assert_eq!(claude_guidance.env_var_hint, Some("ANTHROPIC_API_KEY"));

    let mut custom_claude = claude;
    custom_claude.options = HarnessOptions {
        command: "/Applications/Claude CLI/claude".to_string(),
        ..HarnessOptions::default_for(HarnessType::Claude)
    };
    let custom_guidance =
        harnesses.resolve_auth_guidance(Some(&custom_claude), Some(HarnessType::Claude));
    assert_eq!(
        custom_guidance.login_command.as_deref(),
        Some("\"/Applications/Claude CLI/claude\" auth login")
    );

    let codex = find_builtin(HarnessType::Codex);
    let codex_guidance = harnesses.resolve_auth_guidance(Some(&codex), Some(HarnessType::Codex));
    assert_eq!(codex_guidance.login_command.as_deref(), Some("codex login"));
    assert_eq!(codex_guidance.env_var_hint, Some("OPENAI_API_KEY"));

    let dsh = find_builtin(HarnessType::Dsh);
    let dsh_guidance = harnesses.resolve_auth_guidance(Some(&dsh), Some(HarnessType::Dsh));
    assert_eq!(dsh_guidance.login_command, None);
    assert_eq!(dsh_guidance.env_var_hint, Some("DEEPSEEK_API_KEY"));

    let antigravity = find_builtin(HarnessType::Antigravity);
    let agy_guidance =
        harnesses.resolve_auth_guidance(Some(&antigravity), Some(HarnessType::Antigravity));
    assert_eq!(agy_guidance.provider_name, "Antigravity");
    assert_eq!(agy_guidance.login_command, None);
    assert_eq!(agy_guidance.env_var_hint, None);
    assert_eq!(
        agy_guidance.custom_hint_i18n_key,
        Some("auth_required.hint_antigravity")
    );

    let acp = test_provider(
        "gemini-acp",
        "Gemini CLI",
        "geminicli",
        false,
        4,
        HarnessOptions {
            preset: Some("gemini-cli".to_string()),
            command: "gemini".to_string(),
            ..HarnessOptions::default_for(HarnessType::Acp)
        },
    );
    let acp_guidance = harnesses.resolve_auth_guidance(Some(&acp), Some(HarnessType::Acp));

    assert_eq!(acp_guidance.provider_name, "Gemini CLI");
    assert_eq!(acp_guidance.login_command, None);
    assert_eq!(acp_guidance.env_var_hint, None);
}

#[test]
fn resolve_provider_home_dir_honors_last_match_wins_unset_and_global_env() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let claude_harness = harnesses.get(HarnessType::Claude).expect("claude");

    let mut provider = harnesses
        .default_builtin_providers()
        .into_iter()
        .find(|p| p.ty() == HarnessType::Claude)
        .expect("claude builtin");

    let global = vec![env_var("g1", "CLAUDE_CONFIG_DIR", "/global/claude", None)];

    assert_eq!(
        resolve_provider_home_dir_with_env(
            claude_harness.descriptor(),
            claude_harness.config_ops(),
            &provider,
            &global,
            Some(Path::new("/fallback/claude")),
        ),
        Some(PathBuf::from("/global/claude"))
    );

    provider.env = vec![
        env_var("p1", "CLAUDE_CONFIG_DIR", "/first/claude", None),
        env_var("p2", "CLAUDE_CONFIG_DIR", "/second/claude", None),
    ];

    assert_eq!(
        resolve_provider_home_dir_with_env(
            claude_harness.descriptor(),
            claude_harness.config_ops(),
            &provider,
            &global,
            Some(Path::new("/fallback/claude")),
        ),
        Some(PathBuf::from("/second/claude"))
    );

    provider
        .env
        .push(env_var("p3", "CLAUDE_CONFIG_DIR", "", Some(true)));
    provider
        .env
        .push(env_var("p4", "HOME", "/virtual/home", None));
    provider
        .env
        .push(env_var("p5", "USERPROFILE", "/virtual/home", None));

    assert_eq!(
        resolve_provider_home_dir_with_env(
            claude_harness.descriptor(),
            claude_harness.config_ops(),
            &provider,
            &global,
            Some(Path::new("/fallback/claude")),
        ),
        Some(PathBuf::from("/virtual/home").join(".claude"))
    );
}

#[test]
fn custom_api_env_launch_specs_and_previews_cover_all_five_harnesses() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());

    let mut codex = test_provider(
        "codex-custom",
        "Custom Codex",
        "codex",
        false,
        2,
        HarnessOptions {
            custom_api: Some(ProviderApiConfig::redacted(
                "https://codex-gw.example/v1",
                true,
            )),
            ..HarnessOptions::default_for(HarnessType::Codex)
        },
    );

    codex.env = vec![
        env_var(
            "old-url",
            "OPENAI_BASE_URL",
            "https://stale.example/v1",
            None,
        ),
        env_var("unset-key", "OPENAI_API_KEY", "", Some(true)),
    ];

    let mut codex_secrets = ResolvedProviderSecrets::from_unsaved_provider(&codex);
    codex_secrets.custom_api_key = Some("sk-codex-gw".to_string());
    codex_secrets.custom_api_secret_stored = true;

    let claude = test_provider(
        "claude-custom",
        "Custom Claude",
        "claudecode",
        false,
        1,
        HarnessOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://claude-gw.example",
                "sk-ant-gw",
            )),
            ..HarnessOptions::default_for(HarnessType::Claude)
        },
    );
    let claude_secrets = ResolvedProviderSecrets::from_unsaved_provider(&claude);

    let dsh = test_provider(
        "dsh-custom",
        "DeepSeek",
        "deepseek",
        false,
        3,
        HarnessOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://ds-gw.example",
                "sk-ds-gw",
            )),
            ..HarnessOptions::default_for(HarnessType::Dsh)
        },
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
        let harness = harnesses.get(provider.ty()).expect("harness");
        let resolved =
            resolve_effective_provider_env_with_ops(provider, harness.config_ops(), secrets, &[]);
        assert_env_map(&resolved.overrides, expected);

        if let Some(key) = not_unset {
            assert!(!resolved.unset_env.iter().any(|k| k == key));
        }
    }

    let agy_harness = harnesses.get(HarnessType::Antigravity).expect("agy");

    let agy_provider = test_provider(
        "agy-custom",
        "Antigravity",
        "antigravity",
        false,
        0,
        HarnessOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://agy-gw.example",
                "sk-agy",
            )),
            ..HarnessOptions::default_for(HarnessType::Antigravity)
        },
    );

    assert_eq!(
        agy_harness
            .config_ops()
            .build_launch_spec(&agy_provider.options)
            .args,
        ["acp", "--cloud_code_endpoint", "https://agy-gw.example"]
    );

    let agy_preview = build_command_preview_for_platform_with_harness(
        agy_harness.as_ref(),
        &agy_provider,
        &[],
        false,
    );
    assert!(agy_preview.contains("GEMINI_API_KEY=***"));
    assert!(!agy_preview.contains("sk-agy"));

    let acp_harness = harnesses.get(HarnessType::Acp).expect("acp");

    let gemini_acp = test_provider(
        "gemini-acp",
        "Gemini CLI",
        "gemini-cli",
        false,
        4,
        HarnessOptions {
            preset: Some("gemini-cli".to_string()),
            command: "gemini".to_string(),
            args: vec!["--acp".to_string()],
            custom_api: Some(ProviderApiConfig::redacted(
                "https://proxy.example/gemini",
                true,
            )),
            ..HarnessOptions::default_for(HarnessType::Acp)
        },
    );

    let gemini_spec = acp_harness
        .config_ops()
        .custom_api_spec(&gemini_acp.options);

    assert_eq!(gemini_spec.endpoint_env, Some("GOOGLE_GEMINI_BASE_URL"));
    assert_eq!(gemini_spec.api_key_env, Some("GEMINI_API_KEY"));

    let gemini_preview = build_command_preview_for_platform_with_harness(
        acp_harness.as_ref(),
        &gemini_acp,
        &[],
        false,
    );
    assert!(gemini_preview.contains("GOOGLE_GEMINI_BASE_URL=https://proxy.example/gemini"));
    assert!(gemini_preview.contains("GEMINI_API_KEY=***"));

    let claude_preview = build_command_preview_for_platform_with_harness(
        harnesses.get(HarnessType::Claude).unwrap().as_ref(),
        &claude,
        &[],
        false,
    );
    assert!(claude_preview.contains("--allow-dangerously-skip-permissions"));
    assert!(claude_preview.contains("ANTHROPIC_BASE_URL=https://claude-gw.example"));
    assert!(claude_preview.contains("ANTHROPIC_API_KEY=***"));
}

#[test]
fn antigravity_mode_defaults_template_override_and_saved_model_suffix_resolution() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let agy_ops = harnesses
        .get(HarnessType::Antigravity)
        .unwrap()
        .config_ops();
    let acp_ops = harnesses.get(HarnessType::Acp).unwrap().config_ops();
    let codex_ops = harnesses.get(HarnessType::Codex).unwrap().config_ops();
    let dsh_ops = harnesses.get(HarnessType::Dsh).unwrap().config_ops();

    let mut antigravity = test_provider(
        "antigravity",
        "Antigravity",
        "antigravity",
        true,
        0,
        HarnessOptions::default_for(HarnessType::Antigravity),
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

    let mode_opt = agy_ops.default_mode_option();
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
        HarnessOptions {
            command: "agent".to_string(),
            ..HarnessOptions::default_for(HarnessType::Acp)
        },
    );

    assert_eq!(
        resolve_provider_default_mode_with_ops(&antigravity, agy_ops).as_deref(),
        Some("auto")
    );
    assert_eq!(
        resolve_provider_default_mode_with_ops(&agy_legacy_ask, agy_ops).as_deref(),
        Some("default")
    );
    assert_eq!(
        resolve_provider_default_mode_with_ops(&generic_acp, acp_ops).as_deref(),
        None
    );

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
        agy_ops.match_saved_model_slug("gemini-4-neon-xhigh", &live_template[1].options),
        Some("gemini-4-neon")
    );

    let prestart = build_prestart_config_options_with_ops(
        &antigravity,
        &[],
        Some(&live_template),
        None,
        Some("gemini-4-neon-xhigh"),
        None,
        agy_ops,
    );
    assert_eq!(find_opt(&prestart, "mode").current_value, "auto");
    assert_eq!(find_opt(&prestart, "model").current_value, "gemini-4-neon");
    assert_eq!(find_opt(&prestart, "thought_level").current_value, "xhigh");

    let codex = test_provider(
        "codex",
        "Codex",
        "codex",
        true,
        2,
        HarnessOptions::default_for(HarnessType::Codex),
    );
    let codex_opts =
        build_prestart_config_options_with_ops(&codex, &[], None, None, None, None, codex_ops);
    assert!(opt_values(find_opt(&codex_opts, "mode")).contains(&"full-access"));

    let dsh = test_provider(
        "dsh",
        "DeepSeek",
        "deepseek",
        true,
        3,
        HarnessOptions::default_for(HarnessType::Dsh),
    );
    let dsh_opts =
        build_prestart_config_options_with_ops(&dsh, &[], None, None, None, None, dsh_ops);
    assert_eq!(find_opt(&dsh_opts, "mode").current_value, "workspace-write");
}

#[test]
fn custom_endpoint_detection_curation_dsh_prefix_strip_and_runtime_equality() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let builtins = harnesses.default_builtin_providers();

    let agy_base = builtins
        .iter()
        .find(|p| p.ty() == HarnessType::Antigravity)
        .expect("antigravity builtin")
        .clone();

    let agy_ops = harnesses
        .get(HarnessType::Antigravity)
        .unwrap()
        .config_ops();

    let mut agy_unrelated = agy_base.clone();
    agy_unrelated.options.args = vec!["--verbose".to_string()];
    let mut agy_endpoint_arg = agy_base.clone();
    agy_endpoint_arg.options.args =
        vec!["--cloud-code-endpoint=https://agy-proxy.example".to_string()];

    assert!(!provider_has_custom_endpoint_with_ops(&agy_base, agy_ops));
    assert!(!provider_has_custom_endpoint_with_ops(
        &agy_unrelated,
        agy_ops
    ));
    assert!(provider_has_custom_endpoint_with_ops(
        &agy_endpoint_arg,
        agy_ops
    ));

    let codex_custom = test_provider(
        "codex-custom",
        "Codex Proxy",
        "codex",
        false,
        1,
        HarnessOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example/v1",
                "sk-test",
            )),
            ..HarnessOptions::default_for(HarnessType::Codex)
        },
    );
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

    let dsh_custom = test_provider(
        "dsh-custom",
        "DSH Custom",
        "deepseek",
        false,
        2,
        HarnessOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://ds.example/v1",
                "sk-ds",
            )),
            ..HarnessOptions::default_for(HarnessType::Dsh)
        },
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
        let ops = harnesses.get(provider.ty()).unwrap().config_ops();
        let curated = apply_provider_model_curation_with_ops(raw_opts, provider, &discovered, ops);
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
    assert!(!harnesses.is_runtime_config_equal(&dsh_custom, &dsh_custom_edited));
}
