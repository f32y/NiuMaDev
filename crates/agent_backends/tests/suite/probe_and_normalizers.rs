use std::collections::BTreeMap;
#[cfg(windows)]
use std::env;
use std::fs;
use std::path::Path;
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant};

use nmd_agent_backends::acp::normalize::extract_acp_prompt_usage_metrics;
use nmd_agent_backends::builtin_registry;
use nmd_agent_backends::claude::normalize::{
    ClaudeModelDescriptor, claude_models_to_discovered, extract_claude_tool_output,
    extract_claude_turn_usage_metrics,
};
use nmd_agent_backends::codex::normalize::{
    extract_codex_turn_usage_metrics, normalize_codex_item_completed_event,
};
use nmd_agent_backends::dsh::normalize::{
    extract_dsh_assistant_event_usage_metrics, extract_dsh_assistant_usage_metrics,
    extract_dsh_tool_result_patch, normalize_dsh_session_stats, normalize_dsh_token_usage,
};
use nmd_agent_core::agent_client::{InlineImageSource, TranscriptEvent, TurnUsageMetricsScope};
use nmd_agent_core::harness::HarnessRegistryInit;
use nmd_agent_core::provider_env::EffectiveProviderEnv;
use nmd_base::id::ProviderId;
use nmd_chat::metrics_tracker::{MetricsUpdate, SessionMetricsTracker};
use nmd_chat::model_discovery::{EndpointAuth, resolve_endpoint_target};
use nmd_chat::provider_ops::{
    OnboardingDetectState, build_acp_preset_provider_config, detect_onboarding_harnesses_with_env,
    verify_provider_draft,
};
use nmd_protocol::provider::{ProviderApiProtocol, ProviderStatus, ProviderType};
use nmd_storage::provider::{HarnessOptions, ProviderApiConfig, ProviderConfig, ProviderEnvVar};
use nmd_storage::secret_cipher::ResolvedProviderSecrets;
use serde_json::json;

fn make_provider(id: &str, options: HarnessOptions) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: id.to_string(),
        icon: id.to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options,
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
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

#[test]
fn dsh_session_projections_supply_cache_and_decode_totals() {
    let mut tracker = SessionMetricsTracker::new(None);

    let (_, usage_sample) = normalize_dsh_token_usage(&json!({
        "uncachedInputTokens": 1_000,
        "outputTokens": 500,
        "cacheReadTokens": 8_500,
        "cacheWriteTokens": 500
    }));
    let usage_sample = usage_sample.expect("tokenUsage projection");

    let (_, stats_sample) = normalize_dsh_session_stats(&json!({
        "turns": 2,
        "steps": 3,
        "llmMs": 6_000,
        "toolMs": 1_200,
        "ttftMs": 900,
        "ttftSteps": 3,
        "decodeMs": 5_000,
        "decodeTokens": 250
    }));
    let stats_sample = stats_sample.expect("sessionStats projection");

    let MetricsUpdate::EmitNow(Some(after_usage)) =
        tracker.record_usage_sample(&usage_sample, 1_000)
    else {
        panic!("expected idle session projection emit");
    };

    assert_eq!(after_usage.total_input_tokens, Some(10_000));
    assert_eq!(after_usage.cached_read_tokens, Some(8_500));
    assert_eq!(after_usage.cache_write_tokens, Some(500));
    assert_eq!(after_usage.cache_hit_rate, Some(0.85));
    assert_eq!(after_usage.tokens_per_sec, None);

    let MetricsUpdate::EmitNow(Some(after_stats)) =
        tracker.record_usage_sample(&stats_sample, 1_001)
    else {
        panic!("expected sessionStats projection emit");
    };

    assert_eq!(after_stats.output_tokens, Some(250));
    assert_eq!(after_stats.generation_ms, Some(5_000));
    assert_eq!(after_stats.tokens_per_sec, Some(50.0));
    assert!(!after_stats.tokens_per_sec_estimated);

    // Identical projection emits nothing (avoids unnecessary GPUI redraws).
    assert_eq!(
        tracker.record_usage_sample(&stats_sample, 1_002),
        MetricsUpdate::None
    );
}

#[test]
fn four_driver_usage_extractors_normalize_cache_and_output_samples() {
    let claude = extract_claude_turn_usage_metrics(
        TurnUsageMetricsScope::Turn,
        None,
        Some(&json!({
            "input_tokens": 120,
            "cache_creation_input_tokens": 80,
            "cache_read_input_tokens": 800,
            "output_tokens": 64
        })),
        Some(310),
    )
    .expect("claude sample");

    assert_eq!(claude.total_input_tokens, Some(1_000));
    assert_eq!(claude.cached_read_tokens, Some(800));
    assert_eq!(claude.cache_write_tokens, Some(80));
    assert_eq!(claude.output_tokens, Some(64));
    assert_eq!(claude.api_ttft_ms, Some(310));

    let codex = extract_codex_turn_usage_metrics(&json!({
        "last": {
            "inputTokens": 2_000,
            "cachedInputTokens": 1_500,
            "outputTokens": 0,
            "reasoningOutputTokens": 90
        },
        "total": {
            "outputTokens": 240
        }
    }))
    .expect("codex sample");

    assert_eq!(codex.total_input_tokens, Some(2_000));
    assert_eq!(codex.cached_read_tokens, Some(1_500));
    assert_eq!(codex.output_tokens, Some(90));
    assert_eq!(codex.cumulative_output_tokens, Some(240));
    assert_eq!(codex.thought_tokens, Some(90));

    let dsh = extract_dsh_assistant_usage_metrics(&json!({
        "stream": [
            {
                "type": "chunk",
                "chunk": {
                    "type": "usage",
                    "usage": {
                        "inputTokens": 300,
                        "cacheReadTokens": 600,
                        "cacheWriteTokens": 100,
                        "outputTokens": 45
                    }
                }
            }
        ]
    }))
    .expect("dsh sample");

    assert_eq!(dsh.total_input_tokens, Some(1_000));
    assert_eq!(dsh.cached_read_tokens, Some(600));
    assert_eq!(dsh.cache_write_tokens, Some(100));
    assert_eq!(dsh.output_tokens, Some(45));

    let dsh_event = json!({
        "type": "assistant/message",
        "time": 2_400,
        "data": {
            "usage": {
                "inputTokens": 200,
                "cacheReadTokens": 800,
                "outputTokens": 70
            },
            "stream": [
                { "type": "chunk", "time": 1_000, "chunk": { "type": "block-start", "blockType": "text" } },
                { "type": "text-chunks", "time0": 1_100, "dt": [300], "texts": ["", "Hello"] }
            ]
        }
    });

    let dsh_event_sample =
        extract_dsh_assistant_event_usage_metrics(dsh_event.as_object().unwrap())
            .expect("dsh event sample");

    assert_eq!(dsh_event_sample.decode_ms, Some(1_000));
    assert_eq!(dsh_event_sample.output_tokens, Some(70));

    // ACP agent reporting non-cached inputTokens separately from cachedReadTokens.
    let acp_additive = extract_acp_prompt_usage_metrics(&json!({
        "inputTokens": 200,
        "cachedReadTokens": 800,
        "outputTokens": 50,
        "thoughtTokens": 30,
        "totalTokens": 1_080
    }))
    .expect("acp additive sample");
    assert_eq!(acp_additive.total_input_tokens, Some(1_000));
    assert_eq!(acp_additive.cached_read_tokens, Some(800));
    assert_eq!(acp_additive.output_tokens, Some(80));
    assert_eq!(acp_additive.thought_tokens, Some(30));

    // Antigravity ACP format where outputTokens already includes thoughtTokens.
    let acp_antigravity = extract_acp_prompt_usage_metrics(&json!({
        "inputTokens": 13_969,
        "cachedReadTokens": 11_496,
        "outputTokens": 309,
        "thoughtTokens": 276,
        "totalTokens": 25_774
    }))
    .expect("acp antigravity sample");
    assert_eq!(acp_antigravity.total_input_tokens, Some(25_465));
    assert_eq!(acp_antigravity.cached_read_tokens, Some(11_496));
    assert_eq!(acp_antigravity.output_tokens, Some(309));
    assert_eq!(acp_antigravity.thought_tokens, Some(276));

    // ACP agent reporting inputTokens inclusive of cachedReadTokens.
    let acp_inclusive = extract_acp_prompt_usage_metrics(&json!({
        "inputTokens": 1_000,
        "cachedReadTokens": 800,
        "outputTokens": 50,
        "totalTokens": 1_050
    }))
    .expect("acp inclusive sample");
    assert_eq!(acp_inclusive.total_input_tokens, Some(1_000));
    assert_eq!(acp_inclusive.cached_read_tokens, Some(800));
    assert_eq!(acp_inclusive.output_tokens, Some(50));
    assert_eq!(acp_inclusive.thought_tokens, None);
}

#[test]
fn backend_normalizers_extract_inline_images_and_claude_models() {
    let anthropic_block = json!({
        "type": "image",
        "source": { "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo=" }
    });

    let claude_tool_content = json!([
        { "type": "text", "text": "Read screenshot" },
        anthropic_block
    ]);
    let claude_out = extract_claude_tool_output("Read", Some(&claude_tool_content), None);
    assert_eq!(claude_out.output_text.as_deref(), Some("Read screenshot"));
    assert_eq!(claude_out.images.len(), 1);

    let codex_mcp = json!({
        "id": "mcp-1",
        "type": "mcpToolCall",
        "server": "browser",
        "tool": "screenshot",
        "status": "completed",
        "result": {
            "content": [{ "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" }]
        }
    });

    assert!(matches!(
        normalize_codex_item_completed_event(codex_mcp.as_object().unwrap(), None),
        Some(TranscriptEvent::ToolCallUpdated(update)) if update.images.len() == 1
    ));

    let codex_view = json!({ "id": "view-1", "type": "imageView", "path": "shot.png" });

    assert!(matches!(
        normalize_codex_item_completed_event(codex_view.as_object().unwrap(), None),
        Some(TranscriptEvent::ToolCallUpdated(update))
            if matches!(update.images.as_slice(), [InlineImageSource::LocalFile { path }] if path == "shot.png")
    ));

    let dsh_result = json!({
        "message": {
            "content": [{
                "type": "tool-result",
                "toolCallId": "dsh-tc-1",
                "content": [
                    { "type": "text", "text": "ok" },
                    { "type": "image", "mediaType": "image/png", "data": "iVBORw0KGgo=" }
                ]
            }]
        }
    });
    let dsh_patch =
        extract_dsh_tool_result_patch(&dsh_result, Some("read_image")).expect("dsh patch");

    assert_eq!(dsh_patch.output_text.as_deref(), Some("ok"));
    assert_eq!(dsh_patch.images.len(), 1);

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

#[test]
fn resolve_endpoint_target_defaults_protocol_by_harness_and_honors_override() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());

    let claude = make_provider(
        "claude-custom",
        HarnessOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example",
                "sk-ant-1",
            )),
            ..HarnessOptions::default_for(ProviderType::Claude)
        },
    );

    let env = EffectiveProviderEnv::default();
    let shell = BTreeMap::new();
    let target = resolve_endpoint_target(&harnesses, &claude, &env, Some("sk-ant-1"), &shell)
        .expect("claude target");
    assert_eq!(target.protocol, ProviderApiProtocol::Anthropic);
    assert_eq!(
        target.auth,
        EndpointAuth::AnthropicKeyWithBearerFallback("sk-ant-1".to_string())
    );
    let mut claude_bedrock = claude.clone();

    let mut bedrock_env = EffectiveProviderEnv::default();
    bedrock_env
        .overrides
        .insert("CLAUDE_CODE_USE_BEDROCK".to_string(), "1".to_string());

    assert!(
        resolve_endpoint_target(
            &harnesses,
            &claude_bedrock,
            &bedrock_env,
            Some("sk-ant-1"),
            &shell
        )
        .is_none()
    );

    // An explicit protocol override bypasses the Bedrock auto-skip.
    claude_bedrock.options.set_custom_api(Some(
        ProviderApiConfig::with_plaintext_key("https://proxy.example", "sk-ant-1")
            .with_protocol(Some(ProviderApiProtocol::OpenAi)),
    ));

    let override_target = resolve_endpoint_target(
        &harnesses,
        &claude_bedrock,
        &bedrock_env,
        Some("sk-ant-1"),
        &shell,
    )
    .expect("override target");
    assert_eq!(override_target.protocol, ProviderApiProtocol::OpenAi);
    assert_eq!(
        override_target.auth,
        EndpointAuth::Bearer("sk-ant-1".to_string())
    );

    let gemini_acp = make_provider(
        "gemini-acp",
        HarnessOptions {
            preset: Some("gemini-cli".to_string()),
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://gemini-proxy.example",
                "gm-key",
            )),
            ..HarnessOptions::default_for(ProviderType::Acp)
        },
    );

    let gemini_target =
        resolve_endpoint_target(&harnesses, &gemini_acp, &env, Some("gm-key"), &shell)
            .expect("gemini target");
    assert_eq!(gemini_target.protocol, ProviderApiProtocol::Gemini);

    let agy = make_provider(
        "agy-custom",
        HarnessOptions {
            args: vec![
                "--cloud_code_endpoint".to_string(),
                "https://cc.example".to_string(),
            ],
            ..HarnessOptions::default_for(ProviderType::Antigravity)
        },
    );
    let agy_target =
        resolve_endpoint_target(&harnesses, &agy, &env, None, &shell).expect("agy target");

    assert_eq!(agy_target.protocol, ProviderApiProtocol::CloudCode);
    assert_eq!(agy_target.base_url, "https://cc.example");

    let mut dsh = make_provider("dsh-env", HarnessOptions::default_for(ProviderType::Dsh));

    dsh.env.push(ProviderEnvVar {
        id: "e1".to_string(),
        name: "DEEPSEEK_BASE_URL".to_string(),
        value: "https://ds-proxy.example/v1".to_string(),
        enabled: true,
        sensitive: false,
        unset: None,
        redacted: None,
    });

    let mut dsh_env = EffectiveProviderEnv::default();
    dsh_env.overrides.insert(
        "DEEPSEEK_BASE_URL".to_string(),
        "https://ds-proxy.example/v1".to_string(),
    );
    dsh_env
        .overrides
        .insert("DEEPSEEK_API_KEY".to_string(), "sk-ds".to_string());

    let dsh_target =
        resolve_endpoint_target(&harnesses, &dsh, &dsh_env, None, &shell).expect("dsh target");
    assert_eq!(dsh_target.protocol, ProviderApiProtocol::OpenAi);
    assert_eq!(dsh_target.base_url, "https://ds-proxy.example/v1");
    assert_eq!(dsh_target.auth, EndpointAuth::Bearer("sk-ds".to_string()));

    let codex_no_endpoint =
        make_provider("codex", HarnessOptions::default_for(ProviderType::Codex));
    assert!(resolve_endpoint_target(&harnesses, &codex_no_endpoint, &env, None, &shell).is_none());
}

#[test]
fn build_acp_preset_provider_config_validates_builtin_presets() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());

    let gemini =
        build_acp_preset_provider_config(&harnesses, "gemini-cli", 4).expect("gemini preset");
    assert_eq!(gemini.name, "Gemini CLI");
    assert_eq!(gemini.icon, "gemini-cli");
    assert!(gemini.enabled && !gemini.is_builtin);
    assert_eq!(gemini.sort_order, 4);

    assert_eq!(gemini.ty(), ProviderType::Acp);
    assert_eq!(gemini.options.preset.as_deref(), Some("gemini-cli"));
    assert_eq!(gemini.options.command, "gemini");
    assert_eq!(gemini.options.args, ["--acp"]);

    for invalid in ["custom", "nonexistent"] {
        assert!(build_acp_preset_provider_config(&harnesses, invalid, 5).is_none());
    }
}

#[tokio::test]
async fn verify_provider_draft_handles_disabled_missing_and_real_script() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let empty_secrets = ResolvedProviderSecrets::default();

    let mut disabled = make_provider("claude", HarnessOptions::default_for(ProviderType::Claude));
    disabled.enabled = false;

    assert_eq!(
        verify_provider_draft(&harnesses, &disabled, &empty_secrets, &[], false)
            .await
            .status,
        ProviderStatus::Disabled
    );

    let mut missing = make_provider("claude", HarnessOptions::default_for(ProviderType::Claude));
    missing.options.command = "/nonexistent/path/nmd-missing-cli-binary".to_string();

    let snap = verify_provider_draft(&harnesses, &missing, &empty_secrets, &[], true).await;
    assert_eq!(snap.status, ProviderStatus::NotFound);
    assert!(!snap.installed);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("fake-claude");
        fs::write(&script, "#!/bin/sh\necho '2.4.1 (Fake Claude)'\n").expect("write script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut ready = make_provider("claude", HarnessOptions::default_for(ProviderType::Claude));
        ready.options.command = script.to_string_lossy().into_owned();

        let snap = verify_provider_draft(&harnesses, &ready, &empty_secrets, &[], true).await;
        assert_eq!(snap.status, ProviderStatus::Ready);
        assert!(snap.installed);
        assert_eq!(snap.version.as_deref(), Some("2.4.1"));
    }
}

#[tokio::test]
async fn detect_onboarding_harnesses_distinguishes_installed_npx_and_acp_presets() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let temp_dir = tempfile::tempdir().expect("temp dir");

    for (name, ver) in [
        ("claude", "claude 1.4.2"),
        ("npx", "10.9.0"),
        ("gemini", "gemini 0.3.1"),
        ("opencode", "opencode 0.8.0"),
    ] {
        write_stub_cli(temp_dir.path(), name, ver);
    }

    let mut providers = harnesses.default_builtin_providers();

    if let Some(claude) = providers.iter_mut().find(|p| p.id.as_str() == "claude") {
        claude.enabled = false;
    }

    let existing_opencode =
        build_acp_preset_provider_config(&harnesses, "opencode", 4).expect("opencode preset");
    providers.push(existing_opencode.clone());

    let candidates = detect_onboarding_harnesses_with_env(
        Arc::clone(&harnesses),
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
        Arc::clone(&harnesses),
        harnesses.default_builtin_providers(),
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

#[cfg(unix)]
#[tokio::test]
async fn detect_onboarding_harnesses_runs_same_harness_probes_concurrently() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("temp dir");
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let mut providers = Vec::new();

    for idx in 1..=3 {
        let name = format!("slow-acp-{idx}");
        let script_path = temp_dir.path().join(&name);
        fs::write(&script_path, "#!/bin/sh\nsleep 0.35\necho \"1.0.0\"\n").expect("write script");
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");

        let mut opts = HarnessOptions::default_for(ProviderType::Acp);
        opts.command = script_path.to_string_lossy().into_owned();
        providers.push(make_provider(&name, opts));
    }

    let start = Instant::now();

    let candidates = detect_onboarding_harnesses_with_env(
        harnesses,
        providers,
        BTreeMap::new(),
        Vec::new(),
        controlled_path_env(temp_dir.path()),
    )
    .await;

    let elapsed = start.elapsed();

    let ids: Vec<&str> = candidates
        .iter()
        .filter_map(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()))
        .collect();
    assert_eq!(ids, vec!["slow-acp-1", "slow-acp-2", "slow-acp-3"]);

    for candidate in &candidates {
        assert_eq!(candidate.detect_state, OnboardingDetectState::Installed);
        assert_eq!(candidate.version.as_deref(), Some("1.0.0"));
    }

    assert!(
        elapsed < Duration::from_millis(900),
        "three 350ms ACP probes should run concurrently (<900ms), took {elapsed:?}"
    );
}

#[tokio::test]
async fn antigravity_background_task_output_reads_disk_log_and_global_env_when_provider_missing() {
    use nmd_base::id::{BackgroundTaskId, ChatId, ExternalChatId};
    use nmd_protocol::chat::{
        BackgroundTask, BackgroundTaskStatus, BackgroundTaskType, ChatBackendMeta,
    };
    use nmd_protocol::workspace::{ChatLifecycle, ChatType};
    use nmd_storage::records::ChatRecord;

    use crate::common::BackendTestHarness;

    let ag_home_provider = tempfile::tempdir().expect("provider ag home");
    let ag_home_global = tempfile::tempdir().expect("global ag home");

    let mut provider = make_provider(
        "ag-provider",
        HarnessOptions::default_for(ProviderType::Antigravity),
    );

    provider.env.push(ProviderEnvVar {
        id: "ag-home".to_string(),
        name: "AG_HOME".to_string(),
        value: ag_home_provider.path().to_string_lossy().into_owned(),
        enabled: true,
        sensitive: false,
        unset: None,
        redacted: None,
    });

    let harness = BackendTestHarness::start_with_registry(
        "ws-ag-bg",
        "AG BG",
        Some("ag-provider"),
        provider,
        builtin_registry(HarnessRegistryInit::default()),
        20,
        (),
    )
    .await;

    let provider_log_dir = ag_home_provider
        .path()
        .join("brain")
        .join("conv-provider")
        .join(".system_generated")
        .join("tasks");
    fs::create_dir_all(&provider_log_dir).expect("mkdir provider tasks");

    fs::write(
        provider_log_dir.join("bg-provider.log"),
        "full disk output from provider AG_HOME\nline 2\n",
    )
    .expect("write provider log");

    let global_log_dir = ag_home_global
        .path()
        .join("brain")
        .join("conv-orphaned")
        .join(".system_generated")
        .join("tasks");
    fs::create_dir_all(&global_log_dir).expect("mkdir global tasks");

    fs::write(
        global_log_dir.join("bg-global.log"),
        "full disk output from global AG_HOME\n",
    )
    .expect("write global log");

    harness
        .runtime
        .set_global_env(&[ProviderEnvVar {
            id: "global-ag-home".to_string(),
            name: "AG_HOME".to_string(),
            value: ag_home_global.path().to_string_lossy().into_owned(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        }])
        .await
        .expect("save global env");

    let make_record = |chat_id: &str, ext_id: &str, provider_id: Option<&str>| ChatRecord {
        chat_id: ChatId::from(chat_id),
        workspace_id: harness.workspace_id.clone(),
        provider_id: provider_id.map(ProviderId::from),
        provider_type: ProviderType::Antigravity,
        external_chat_id: ExternalChatId::from(ext_id),
        cwd: harness.workspace_dir.to_string_lossy().into_owned(),
        title: chat_id.to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Closed,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let task_provider = BackgroundTask {
        task_id: BackgroundTaskId::from("task-provider"),
        group_id: "grp-1".to_string(),
        turn: 1,
        task_type: BackgroundTaskType::Command,
        label: "cargo test".to_string(),
        command: Some("cargo test".to_string()),
        status: BackgroundTaskStatus::Completed,
        output_file: Some("bg-provider.log".to_string()),
        output_preview: Some("short preview only".to_string()),
        exit_code: Some(0),
        started_at_ms: 1,
        settled_at_ms: Some(3),
        ..BackgroundTask::default()
    };

    let task_orphaned = BackgroundTask {
        task_id: BackgroundTaskId::from("task-orphaned"),
        output_file: Some("bg-global.log".to_string()),
        output_preview: Some("orphaned preview only".to_string()),
        ..task_provider.clone()
    };

    let rec_provider = make_record("chat-bg-provider", "conv-provider", Some("ag-provider"));
    let rec_orphaned = make_record("chat-bg-orphaned", "conv-orphaned", None);
    let task_provider_db = task_provider.clone();
    let task_orphaned_db = task_orphaned.clone();

    harness
        .runtime
        .db()
        .write(move |db| {
            db.upsert_chat(&rec_provider)?;
            db.upsert_chat(&rec_orphaned)?;
            db.upsert_chat_background_task(&rec_provider.chat_id, &task_provider_db, Some(3))?;
            db.upsert_chat_background_task(&rec_orphaned.chat_id, &task_orphaned_db, Some(3))?;
            Ok(())
        })
        .await
        .expect("seed chats and tasks");

    let snap_for_task = harness
        .runtime
        .load_background_task_output_for_task(&ChatId::from("chat-bg-provider"), task_provider)
        .await
        .expect("load_background_task_output_for_task");
    assert_eq!(snap_for_task.chunks.len(), 1);
    assert_eq!(
        snap_for_task.chunks[0].text,
        "full disk output from provider AG_HOME\nline 2\n"
    );

    let snap_by_id = harness
        .runtime
        .load_background_task_output(
            &ChatId::from("chat-bg-provider"),
            &BackgroundTaskId::from("task-provider"),
        )
        .await
        .expect("load_background_task_output")
        .expect("snapshot");

    assert_eq!(
        snap_by_id.chunks[0].text,
        "full disk output from provider AG_HOME\nline 2\n"
    );

    let snap_orphaned = harness
        .runtime
        .load_background_task_output_for_task(&ChatId::from("chat-bg-orphaned"), task_orphaned)
        .await
        .expect("orphaned load_background_task_output_for_task");
    assert_eq!(snap_orphaned.chunks.len(), 1);
    assert_eq!(
        snap_orphaned.chunks[0].text,
        "full disk output from global AG_HOME\n"
    );

    harness.runtime.shutdown().await;
}

#[test]
fn dsh_single_pass_usage_and_stats_preserve_distinct_none_conditions() {
    // Output tokens alone produce a breakdown, but no cache/input metrics sample.
    let (breakdown, metrics) = normalize_dsh_token_usage(&json!({
        "outputTokens": 120
    }));
    let breakdown = breakdown.expect("breakdown should exist for outputTokens");
    assert_eq!(breakdown.output_tokens, Some(120));
    assert!(metrics.is_none());

    // Empty payload with all missing fields returns (None, None).
    assert_eq!(normalize_dsh_token_usage(&json!({})), (None, None));

    // Turns with missing decodeTokens populate ChatSessionStats, while metrics require both decodeMs and decodeTokens.
    let (stats, stats_metrics) = normalize_dsh_session_stats(&json!({
        "turns": 1,
        "decodeMs": 2_000
    }));
    let stats = stats.expect("session stats should exist for turns=1");
    assert_eq!(stats.turns, 1);
    assert!(stats_metrics.is_none());

    // Conversely, decodeMs + zero decodeTokens with all zero counters emits metrics only.
    let (zero_stats, zero_metrics) = normalize_dsh_session_stats(&json!({
        "decodeMs": 2_000,
        "decodeTokens": 0
    }));
    assert!(zero_stats.is_none());
    let zero_metrics =
        zero_metrics.expect("metrics should exist when decodeMs and decodeTokens are present");
    assert_eq!(zero_metrics.decode_ms, Some(2_000));
    assert_eq!(zero_metrics.output_tokens, Some(0));
}

#[cfg(unix)]
#[tokio::test]
async fn dsh_probe_and_onboarding_support_non_executable_js_entrypoints_via_node() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("temp dir");
    let bin_dir = temp_dir.path().join("bin");
    let scripts_dir = temp_dir.path().join("my scripts");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    fs::create_dir_all(&scripts_dir).expect("mkdir scripts");

    // Stub `node` verifying that the script path and `--version` are forwarded.
    let stub_node = bin_dir.join("node");

    fs::write(
        &stub_node,
        "#!/bin/sh\nif [ -f \"$1\" ] && [ \"$2\" = \"--version\" ]; then echo \"dsh 0.9.1\"; else exit 1; fi\n",
    )
    .expect("write stub node");

    fs::set_permissions(&stub_node, fs::Permissions::from_mode(0o755)).expect("chmod stub node");

    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let dsh_probe = harnesses
        .get(ProviderType::Dsh)
        .expect("dsh harness")
        .probe();

    let with_node_env = controlled_path_env(&bin_dir);
    let empty_bin_dir = temp_dir.path().join("empty-bin");
    fs::create_dir_all(&empty_bin_dir).expect("mkdir empty-bin");
    let without_node_env = controlled_path_env(&empty_bin_dir);

    for (rel_path, id) in [
        ("entry.js", "dsh-js"),
        ("entry.mjs", "dsh-mjs"),
        ("entry.cjs", "dsh-cjs"),
        ("my scripts/dsh entry.mjs", "dsh-spaced-mjs"),
    ] {
        let script_path = temp_dir.path().join(rel_path);
        fs::write(&script_path, "console.log('dsh 0.9.1');\n").expect("write js entrypoint");
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o644))
            .expect("chmod non-executable");

        let mut opts = HarnessOptions::default_for(ProviderType::Dsh);
        opts.command = script_path.to_string_lossy().into_owned();
        let provider = make_provider(id, opts);

        let verified = dsh_probe
            .verify_provider(&provider, &with_node_env, false)
            .await;
        assert_eq!(verified.status, ProviderStatus::Ready, "case {id}");
        assert!(verified.installed, "case {id}");
        assert_eq!(verified.version.as_deref(), Some("0.9.1"), "case {id}");
        assert_eq!(
            verified.resolved_path.as_deref(),
            Some(script_path.to_string_lossy().as_ref()),
            "case {id}"
        );

        let candidates = detect_onboarding_harnesses_with_env(
            Arc::clone(&harnesses),
            vec![provider.clone()],
            BTreeMap::new(),
            Vec::new(),
            with_node_env.clone(),
        )
        .await;

        let candidate = candidates
            .iter()
            .find(|c| c.existing_provider_id.as_ref() == Some(&provider.id))
            .expect("dsh onboarding candidate");

        assert_eq!(
            candidate.detect_state,
            OnboardingDetectState::Installed,
            "case {id}"
        );
        assert_eq!(candidate.version.as_deref(), Some("0.9.1"), "case {id}");
        assert_eq!(
            candidate.resolved_path.as_deref(),
            Some(script_path.to_string_lossy().as_ref()),
            "case {id}"
        );

        let missing_node = dsh_probe
            .verify_provider(&provider, &without_node_env, false)
            .await;

        assert_eq!(
            missing_node.status,
            ProviderStatus::NotFound,
            "missing node {id}"
        );
        assert!(!missing_node.installed, "missing node {id}");
        assert!(
            missing_node
                .error
                .as_deref()
                .is_some_and(|err| err.contains("node")),
            "expected node error for {id}, got {:?}",
            missing_node.error
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn dsh_probe_and_onboarding_align_for_local_dsh_only_npx_without_node_and_non_exec_sibling_node()
 {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let dsh_probe = harnesses
        .get(ProviderType::Dsh)
        .expect("dsh harness")
        .probe();

    // Case 1: Only local `dsh` installed (no `npx`). Default empty command must verify Ready
    // and onboard as Installed, while explicit `npx` stays NotFound.
    let local_only_dir = tempfile::tempdir().expect("local only dir");
    write_stub_cli(local_only_dir.path(), "dsh", "dsh 0.2.9");
    let local_only_env = controlled_path_env(local_only_dir.path());

    let default_dsh = make_provider(
        "dsh-default",
        HarnessOptions::default_for(ProviderType::Dsh),
    );
    let verified_default = dsh_probe
        .verify_provider(&default_dsh, &local_only_env, false)
        .await;
    assert_eq!(verified_default.status, ProviderStatus::Ready);
    assert!(verified_default.installed);
    assert_eq!(verified_default.version.as_deref(), Some("0.2.9"));

    let onboard_default = detect_onboarding_harnesses_with_env(
        Arc::clone(&harnesses),
        vec![default_dsh.clone()],
        BTreeMap::new(),
        Vec::new(),
        local_only_env.clone(),
    )
    .await;

    let default_cand = onboard_default
        .iter()
        .find(|c| c.existing_provider_id.as_ref() == Some(&default_dsh.id))
        .expect("default dsh candidate");
    assert_eq!(default_cand.detect_state, OnboardingDetectState::Installed);
    assert_eq!(default_cand.version.as_deref(), Some("0.2.9"));

    let mut explicit_npx_opts = HarnessOptions::default_for(ProviderType::Dsh);
    explicit_npx_opts.command = "npx @deepseek-ai/dsh@0.2.2-rc.5".to_string();
    let explicit_npx = make_provider("dsh-explicit-npx", explicit_npx_opts);
    let verified_explicit = dsh_probe
        .verify_provider(&explicit_npx, &local_only_env, false)
        .await;
    assert_eq!(verified_explicit.status, ProviderStatus::NotFound);

    let onboard_explicit = detect_onboarding_harnesses_with_env(
        Arc::clone(&harnesses),
        vec![explicit_npx.clone()],
        BTreeMap::new(),
        Vec::new(),
        local_only_env,
    )
    .await;

    let explicit_cand = onboard_explicit
        .iter()
        .find(|c| c.existing_provider_id.as_ref() == Some(&explicit_npx.id))
        .expect("explicit npx candidate");
    assert_eq!(explicit_cand.detect_state, OnboardingDetectState::NotFound);

    // Case 2: `npx` symlink -> `npx-cli.js` without `node` in PATH must report NotFound in both
    // verify and onboarding, then become AvailableViaPackageRunner once `node` exists without
    // executing `npx-cli.js`.
    let npx_dir = tempfile::tempdir().expect("npx dir");
    let npx_bin_dir = npx_dir.path().join("bin");
    let npx_lib_dir = npx_dir.path().join("lib");
    fs::create_dir_all(&npx_bin_dir).expect("mkdir npx bin");
    fs::create_dir_all(&npx_lib_dir).expect("mkdir npx lib");

    let npx_cli = npx_lib_dir.join("npx-cli.js");
    fs::write(&npx_cli, "#!/bin/sh\nexit 99\n").expect("write npx-cli.js");
    fs::set_permissions(&npx_cli, fs::Permissions::from_mode(0o755)).expect("chmod npx-cli.js");
    symlink(&npx_cli, npx_bin_dir.join("npx")).expect("symlink npx");

    let npx_no_node_env = controlled_path_env(&npx_bin_dir);
    let verified_no_node = dsh_probe
        .verify_provider(&default_dsh, &npx_no_node_env, false)
        .await;
    assert_eq!(verified_no_node.status, ProviderStatus::NotFound);

    let onboard_no_node = detect_onboarding_harnesses_with_env(
        Arc::clone(&harnesses),
        vec![default_dsh.clone()],
        BTreeMap::new(),
        Vec::new(),
        npx_no_node_env.clone(),
    )
    .await;

    let no_node_cand = onboard_no_node
        .iter()
        .find(|c| c.existing_provider_id.as_ref() == Some(&default_dsh.id))
        .expect("npx no node candidate");
    assert_eq!(no_node_cand.detect_state, OnboardingDetectState::NotFound);

    // Adding `node` makes the pinned npx runner available without executing npx-cli.js.
    write_stub_cli(&npx_bin_dir, "node", "v22.0.0");

    let onboard_with_node = detect_onboarding_harnesses_with_env(
        Arc::clone(&harnesses),
        vec![default_dsh],
        BTreeMap::new(),
        Vec::new(),
        npx_no_node_env,
    )
    .await;

    let with_node_cand = onboard_with_node
        .iter()
        .find(|c| c.existing_provider_id.as_ref().map(|id| id.as_str()) == Some("dsh-default"))
        .expect("npx with node candidate");

    assert_eq!(
        with_node_cand.detect_state,
        OnboardingDetectState::AvailableViaPackageRunner {
            runner: "npx".to_string()
        }
    );

    // Case 3: Non-executable sibling `node` next to JS script must not shadow valid PATH `node`.
    let sibling_dir = tempfile::tempdir().expect("sibling dir");
    let valid_bin = sibling_dir.path().join("bin");
    let script_dir = sibling_dir.path().join("scripts");
    fs::create_dir_all(&valid_bin).expect("mkdir valid bin");
    fs::create_dir_all(&script_dir).expect("mkdir script dir");

    let valid_node = valid_bin.join("node");

    fs::write(
        &valid_node,
        "#!/bin/sh\nif [ -f \"$1\" ] && [ \"$2\" = \"--version\" ]; then echo \"dsh 0.9.2\"; else exit 1; fi\n",
    )
    .expect("write valid node");

    fs::set_permissions(&valid_node, fs::Permissions::from_mode(0o755)).expect("chmod valid node");

    let non_exec_node = script_dir.join("node");
    fs::write(&non_exec_node, "not executable\n").expect("write non-exec sibling node");
    fs::set_permissions(&non_exec_node, fs::Permissions::from_mode(0o644))
        .expect("chmod non-exec sibling node");

    let script = script_dir.join("dsh.mjs");
    fs::write(&script, "console.log('dsh 0.9.2');\n").expect("write dsh.mjs");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).expect("chmod dsh.mjs");

    let mut script_opts = HarnessOptions::default_for(ProviderType::Dsh);
    script_opts.command = script.to_string_lossy().into_owned();
    let script_provider = make_provider("dsh-sibling-node", script_opts);

    let verified_sibling = dsh_probe
        .verify_provider(&script_provider, &controlled_path_env(&valid_bin), false)
        .await;
    assert_eq!(verified_sibling.status, ProviderStatus::Ready);
    assert!(verified_sibling.installed);
    assert_eq!(verified_sibling.version.as_deref(), Some("0.9.2"));
}
