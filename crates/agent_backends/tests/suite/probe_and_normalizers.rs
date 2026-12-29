use std::collections::BTreeMap;
#[cfg(windows)]
use std::env;
use std::fs;
use std::path::Path;
use std::sync::Arc;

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
    extract_dsh_tool_result_patch,
};
use nmd_agent_core::agent_client::{InlineImageSource, TranscriptEvent, TurnUsageMetricsScope};
use nmd_agent_core::harness::HarnessRegistryInit;
#[cfg(unix)]
use nmd_base::id::ProviderId;
use nmd_chat::provider_ops::{
    OnboardingDetectState, build_acp_preset_provider_config, detect_onboarding_harnesses_with_env,
};
#[cfg(unix)]
use nmd_protocol::provider::{ProviderStatus, ProviderType};
#[cfg(unix)]
use nmd_storage::provider::{HarnessOptions, ProviderConfig};
use serde_json::json;

#[cfg(unix)]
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
