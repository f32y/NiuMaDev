//! Built-in [`HarnessRegistry`] assembly with the sole exhaustive [`HarnessType`] instantiation match.

use std::sync::{Arc, Once};

use nmd_agent_core::harness::{Harness, HarnessRegistry, HarnessRegistryInit};
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::HarnessType;

use crate::acp::AcpHarness;
use crate::antigravity::AntigravityHarness;
use crate::claude::ClaudeHarness;
use crate::codex::CodexHarness;
#[cfg(any(test, feature = "test-support"))]
use crate::codex::{CodexProcessPool, CodexServerConnector};
use crate::dsh::DshHarness;
#[cfg(any(test, feature = "test-support"))]
use crate::dsh::{DshProcessPool, DshServerConnector};

fn register_builtin_fallback_paths(registry: &Arc<HarnessRegistry>) {
    static FALLBACK_PATHS_ONCE: Once = Once::new();

    FALLBACK_PATHS_ONCE.call_once(|| {
        let reg = Arc::clone(registry);
        LoginShellEnv::set_extra_fallback_path_provider(Some(Arc::new(move |home, platform| {
            reg.collect_extra_path_search_dirs(home, platform)
        })));
    });
}

/// Builds the production [`HarnessRegistry`] registering every built-in harness backend.
pub fn builtin_registry(init: HarnessRegistryInit) -> Arc<HarnessRegistry> {
    let harnesses = HarnessType::ALL
        .iter()
        .copied()
        .map(|ty| instantiate_builtin(ty, &init))
        .collect();

    let registry = Arc::new(HarnessRegistry::from_harnesses(harnesses));
    register_builtin_fallback_paths(&registry);

    registry
}

fn instantiate_builtin(ty: HarnessType, init: &HarnessRegistryInit) -> Arc<dyn Harness> {
    match ty {
        HarnessType::Antigravity => Arc::new(AntigravityHarness::new(init.client_identity.clone())),
        HarnessType::Claude => Arc::new(ClaudeHarness::new()),
        HarnessType::Codex => Arc::new(CodexHarness::new(init.client_identity.clone())),
        HarnessType::Dsh => Arc::new(DshHarness::new()),
        HarnessType::Acp => Arc::new(AcpHarness::new(init.client_identity.clone())),
    }
}

/// Optional test overrides injecting fake Codex or DSH pools/connectors into [`builtin_registry_with_overrides`].
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct HarnessTestOverrides {
    pub codex_pool: Option<Arc<CodexProcessPool>>,
    pub dsh_pool: Option<Arc<DshProcessPool>>,
    pub codex_connector: Option<Arc<dyn CodexServerConnector>>,
    pub dsh_connector: Option<Arc<dyn DshServerConnector>>,
}

/// Builds a [`HarnessRegistry`] with optional fake Codex/DSH pools or connectors for tests.
#[cfg(any(test, feature = "test-support"))]
pub fn builtin_registry_with_overrides(
    init: HarnessRegistryInit,
    mut overrides: HarnessTestOverrides,
) -> Arc<HarnessRegistry> {
    let harnesses = HarnessType::ALL
        .iter()
        .copied()
        .map(|ty| -> Arc<dyn Harness> {
            match ty {
                HarnessType::Codex => {
                    if let Some(pool) = overrides.codex_pool.take() {
                        Arc::new(CodexHarness::with_pool(pool))
                    } else if let Some(connector) = overrides.codex_connector.take() {
                        Arc::new(CodexHarness::with_connector(
                            connector,
                            init.client_identity.clone(),
                        ))
                    } else {
                        Arc::new(CodexHarness::new(init.client_identity.clone()))
                    }
                }
                HarnessType::Dsh => {
                    if let Some(pool) = overrides.dsh_pool.take() {
                        Arc::new(DshHarness::with_pool(pool))
                    } else if let Some(connector) = overrides.dsh_connector.take() {
                        Arc::new(DshHarness::with_connector(connector))
                    } else {
                        Arc::new(DshHarness::new())
                    }
                }
                other => instantiate_builtin(other, &init),
            }
        })
        .collect();

    Arc::new(HarnessRegistry::from_harnesses(harnesses))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use nmd_agent_core::harness::OnboardingDetectState;
    use nmd_base::id::{ExternalChatId, ProviderId};
    use nmd_protocol::chat::{
        AsyncQuestionAnswer, ConfigSelectOption, McpToolTarget, TranscriptItem,
    };
    use nmd_protocol::provider::{HarnessType, ProviderApiProtocol, ProviderStatus};
    use nmd_protocol::workspace::ExternalChatCandidate;
    use nmd_storage::blob_store::BlobStore;
    use nmd_storage::provider::{
        BUILTIN_ANTIGRAVITY_PROVIDER_ID, HarnessOptions, ProviderApiConfig, ProviderConfig,
        ProviderModelSettings,
    };
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::claude::quota::{
        ClaudeScopedLimitNames, normalize_claude_live_quota_update, update_scoped_limit_name_cache,
    };
    use crate::codex::config::decode_codex_async_question_replies;

    fn test_registry() -> Arc<HarnessRegistry> {
        builtin_registry(HarnessRegistryInit::default())
    }

    fn harness_of(reg: &HarnessRegistry, ty: HarnessType) -> &Arc<dyn Harness> {
        reg.get(ty).expect("registered harness")
    }

    #[test]
    fn builtin_registry_registers_every_harness_and_builds_default_profiles() {
        let reg = test_registry();
        assert_eq!(reg.all().len(), HarnessType::COUNT);

        for &ty in HarnessType::ALL {
            let harness = harness_of(&reg, ty);
            assert_eq!(harness.ty(), ty);
            assert_eq!(harness.descriptor().ty, ty);
            assert!(!harness.descriptor().display_name.is_empty());
            assert!(!harness.templates().is_empty());
            assert_eq!(harness.default_options(None).ty(), ty);
            assert!(harness.config_ops().default_mode_option().is_mode());
        }

        let builtins = reg.default_builtin_providers();
        let ids: Vec<&str> = builtins.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["antigravity", "claude", "codex", "dsh"]);
        assert_eq!(
            reg.default_provider_id(),
            Some(ProviderId::from(BUILTIN_ANTIGRAVITY_PROVIDER_ID))
        );
    }

    #[test]
    fn harness_specific_config_ops_behaviors_are_isolated() {
        let reg = test_registry();

        // ACP gemini-cli preset resolves protocol, command, and display metadata.
        let gemini_opts = harness_of(&reg, HarnessType::Acp).default_options(Some("gemini-cli"));
        assert_eq!(gemini_opts.preset.as_deref(), Some("gemini-cli"));
        assert_eq!(gemini_opts.command, "gemini");
        assert_eq!(gemini_opts.args, vec!["--acp"]);

        let acp_ops = harness_of(&reg, HarnessType::Acp).config_ops();
        let gemini_meta = acp_ops.effective_preset_meta(&gemini_opts);
        assert_eq!(gemini_meta.display_name, "Gemini CLI");
        assert_eq!(gemini_meta.default_command_hint, "gemini");
        let gemini_api = acp_ops.custom_api_spec(&gemini_opts);
        assert_eq!(gemini_api.default_protocol, ProviderApiProtocol::Gemini);
        assert_eq!(gemini_api.endpoint_env, Some("GOOGLE_GEMINI_BASE_URL"));
        assert_eq!(gemini_api.api_key_env, Some("GEMINI_API_KEY"));

        // Antigravity: live autoAllowMcpInAutoMode toggle, mode normalization, effort suffix strip.
        let ag_ops = harness_of(&reg, HarnessType::Antigravity).config_ops();
        assert_eq!(ag_ops.normalize_mode_id("ask").as_deref(), Some("default"));

        let choices = vec![ConfigSelectOption::new("gemini-4-neon", "Gemini 4 Neon")];
        assert_eq!(
            ag_ops.match_saved_model_slug("gemini-4-neon-xhigh", &choices),
            Some("gemini-4-neon")
        );

        let ag_a = ProviderConfig::test("ag-1", "Antigravity", HarnessType::Antigravity);
        let mut ag_b = ag_a.clone();
        ag_b.options
            .set_ext_bool("autoAllowMcpInAutoMode", true, false);

        assert!(ag_ops.is_runtime_config_equal(&ag_a, &ag_b));
        assert!(
            ag_ops
                .resolve_session_policy(&ag_a.options)
                .auto_allows_mcp_in_auto_mode
        );
        assert!(
            ag_ops
                .resolve_session_policy(&ag_b.options)
                .auto_allows_mcp_in_auto_mode
        );
        assert!(!ag_ops.auto_allow_mcp_in_auto_mode(&ag_a.options));
        assert!(ag_ops.auto_allow_mcp_in_auto_mode(&ag_b.options));

        // DSH: custom endpoint model changes affect runtime equality, and custom prefix strips cleanly.
        let dsh_ops = harness_of(&reg, HarnessType::Dsh).config_ops();
        let default_dsh_spec =
            dsh_ops.build_launch_spec(&HarnessOptions::default_for(HarnessType::Dsh));
        assert_eq!(default_dsh_spec.command, "npx");
        assert!(default_dsh_spec.args.iter().any(|arg| arg == "-y"));

        let mut custom_dsh_opts = HarnessOptions::default_for(HarnessType::Dsh);
        custom_dsh_opts.command = "/opt/my dsh/bin/dsh --custom-flag".to_string();

        let parsed_dsh_spec = dsh_ops.build_launch_spec(&custom_dsh_opts);
        assert_eq!(parsed_dsh_spec.command, "/opt/my");
        assert!(
            parsed_dsh_spec
                .args
                .iter()
                .any(|arg| arg == "--custom-flag")
        );
        assert_eq!(
            dsh_ops.normalize_current_model_slug("niumadev-custom/deepseek-reasoner"),
            "deepseek-reasoner"
        );

        assert_eq!(
            harness_of(&reg, HarnessType::Dsh)
                .runtime()
                .shared_mcp_grant_scope(&ProviderId::from("dsh-1"))
                .as_deref(),
            Some("dsh:dsh-1")
        );

        let mut dsh_a = ProviderConfig::test("dsh-1", "DeepSeek", HarnessType::Dsh);

        dsh_a.options = HarnessOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example/v1",
                "sk-test",
            )),
            ..HarnessOptions::default_for(HarnessType::Dsh)
        };

        let mut dsh_b = dsh_a.clone();
        dsh_b.models = Some(ProviderModelSettings {
            default_model: Some("deepseek-reasoner".to_string()),
            ..ProviderModelSettings::default()
        });
        assert!(!dsh_ops.is_runtime_config_equal(&dsh_a, &dsh_b));

        // Codex: async question XML round-trip.
        let codex_ops = harness_of(&reg, HarnessType::Codex).config_ops();

        let answers = vec![AsyncQuestionAnswer {
            source_message_id: "msg-1".to_string(),
            question_index: 0,
            question: "Target env?".to_string(),
            answer: "Staging".to_string(),
        }];
        let encoded = codex_ops.encode_async_question_reply(&answers);
        assert!(encoded.starts_with("<send_user_message_question_reply>"));
        let decoded = decode_codex_async_question_replies(&encoded).expect("decode replies");
        assert_eq!(decoded, answers);
    }

    #[test]
    fn antigravity_hydrate_reads_full_transcript_instead_of_truncated_compact_file() {
        let reg = test_registry();
        let temp = tempdir().expect("temp dir");
        let ag_root = temp.path().join("ag-root");

        let logs_dir = ag_root
            .join("brain")
            .join("conv-full")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).expect("logs dir");

        let compact_path = logs_dir.join("transcript.jsonl");
        let full_path = logs_dir.join("transcript_full.jsonl");

        fs::write(
            &compact_path,
            concat!(
                r#"{"role":"user","timestamp":"2026-04-01T12:00:00Z","text":"Run build"}"#,
                "\n",
                r#"{"role":"assistant","timestamp":"2026-04-01T12:00:01Z","text":"TRUNCATED_COMPACT_REPLY"}"#,
                "\n",
            ),
        )
        .expect("write compact");

        fs::write(
            &full_path,
            concat!(
                r#"{"role":"user","timestamp":"2026-04-01T12:00:00Z","text":"Run build"}"#,
                "\n",
                r#"{"role":"assistant","timestamp":"2026-04-01T12:00:01Z","text":"COMPLETE_UNTRUNCATED_OUTPUT_PAYLOAD"}"#,
                "\n",
            ),
        )
        .expect("write full");

        let ag_archive = harness_of(&reg, HarnessType::Antigravity)
            .archive()
            .expect("ag archive");

        let candidate = ExternalChatCandidate {
            source: HarnessType::Antigravity,
            provider_type: HarnessType::Antigravity,
            backend_id: HarnessType::Antigravity.as_str().to_string(),
            external_chat_id: ExternalChatId::from("conv-full"),
            title: "Run build".to_string(),
            cwd: Some("/tmp/ws".to_string()),
            cwd_matches_workspace: true,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_001_000,
            message_count: Some(2),
            preview_snippet: None,
            model: None,
            git_branch: None,
            file_path: Some(full_path.to_string_lossy().into_owned()),
            file_size_bytes: None,
            matched_provider_ids: Some(vec![ProviderId::from("antigravity")]),
            already_imported: false,
            existing_chat_id: None,
            existing_lifecycle: None,
            was_deleted: false,
            has_external_update: None,
        };

        let preview = ag_archive
            .preview_file_blocking(&candidate, 10)
            .expect("preview");

        assert!(
            preview
                .messages
                .iter()
                .any(|m| m.text == "TRUNCATED_COMPACT_REPLY")
        );

        let blobs = BlobStore::open(temp.path().join("blobs")).expect("open blob store");
        let items = ag_archive.hydrate_file_blocking(&candidate, &blobs);

        let assistant_text = items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
                _ => None,
            })
            .expect("assistant message");
        assert_eq!(assistant_text, "COMPLETE_UNTRUNCATED_OUTPUT_PAYLOAD");
    }

    #[tokio::test]
    async fn acp_and_dsh_probes_filter_by_harness_type_and_handle_disabled_providers() {
        let reg = test_registry();
        let temp = tempdir().expect("temp dir");
        let fake_bin_dir = temp.path().join("bin");
        fs::create_dir_all(&fake_bin_dir).expect("bin dir");

        let write_fake_cli = |name: &str| -> PathBuf {
            let path = fake_bin_dir.join(name);
            fs::write(&path, "#!/bin/sh\necho 1.2.3\n").expect("write cli");

            #[cfg(unix)]
            {
                let mut perms = fs::metadata(&path).expect("meta").permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&path, perms).expect("chmod");
            }

            path
        };

        let acp_bin = write_fake_cli("custom-acp-agent");
        let dsh_bin = write_fake_cli("custom-dsh-agent");

        let mut env = BTreeMap::new();
        env.insert(
            "PATH".to_string(),
            fake_bin_dir.to_string_lossy().into_owned(),
        );

        let codex_provider = ProviderConfig::test("codex-1", "Codex", HarnessType::Codex);

        let mut disabled_acp = ProviderConfig::test("acp-1", "Custom ACP", HarnessType::Acp);
        disabled_acp.enabled = false;
        disabled_acp.options.command = acp_bin.to_string_lossy().into_owned();

        let mut disabled_dsh_bin = ProviderConfig::test("dsh-bin", "DSH Local", HarnessType::Dsh);
        disabled_dsh_bin.enabled = false;
        disabled_dsh_bin.options.command = dsh_bin.to_string_lossy().into_owned();

        let mut disabled_dsh_npx = ProviderConfig::test("dsh-npx", "DSH NPX", HarnessType::Dsh);
        disabled_dsh_npx.enabled = false;

        let mixed = vec![
            codex_provider,
            disabled_acp.clone(),
            disabled_dsh_bin.clone(),
            disabled_dsh_npx.clone(),
        ];

        // Onboarding scans return only matching harness candidates and detect disabled binaries.
        let empty_provider_envs = BTreeMap::new();
        let acp_probe = harness_of(&reg, HarnessType::Acp).probe();
        let acp_candidates = acp_probe
            .detect_onboarding_candidates(&mixed, &env, &empty_provider_envs)
            .await;
        assert!(acp_candidates.iter().all(|c| c.ty == HarnessType::Acp));
        let acp_entry = acp_candidates
            .iter()
            .find(|c| c.existing_provider_id.as_ref() == Some(&ProviderId::from("acp-1")))
            .expect("acp candidate");
        assert_eq!(acp_entry.detect_state, OnboardingDetectState::Installed);
        assert_eq!(acp_entry.currently_enabled, Some(false));

        let dsh_probe = harness_of(&reg, HarnessType::Dsh).probe();
        let dsh_candidates = dsh_probe
            .detect_onboarding_candidates(&mixed, &env, &empty_provider_envs)
            .await;
        assert_eq!(dsh_candidates.len(), 2);
        assert!(dsh_candidates.iter().all(|c| c.ty == HarnessType::Dsh));
        let dsh_bin_entry = dsh_candidates
            .iter()
            .find(|c| c.existing_provider_id.as_ref() == Some(&ProviderId::from("dsh-bin")))
            .expect("dsh binary candidate");
        assert_eq!(dsh_bin_entry.detect_state, OnboardingDetectState::Installed);
        assert_eq!(dsh_bin_entry.currently_enabled, Some(false));

        // Regular verification reports Disabled for disabled providers.
        let dsh_verify = dsh_probe
            .verify_provider(&disabled_dsh_npx, &env, false)
            .await;
        assert_eq!(dsh_verify.status, ProviderStatus::Disabled);

        let acp_verify = acp_probe.verify_provider(&disabled_acp, &env, false).await;
        assert_eq!(acp_verify.status, ProviderStatus::Disabled);

        // ignore_disabled = true probes disabled providers instead of returning Disabled.
        let acp_ignore_disabled = acp_probe.verify_provider(&disabled_acp, &env, true).await;
        assert_eq!(acp_ignore_disabled.status, ProviderStatus::Ready);
        assert!(acp_ignore_disabled.installed);

        // Unquoted DSH binary path containing spaces resolves and probes cleanly.
        let spaced_dir = temp.path().join("my dsh tools");
        fs::create_dir_all(&spaced_dir).expect("spaced dsh dir");
        let spaced_dsh = spaced_dir.join("dsh");
        fs::write(&spaced_dsh, "#!/bin/sh\necho 0.2.5\n").expect("write spaced dsh");

        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&spaced_dsh).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&spaced_dsh, perms).expect("chmod");
        }

        let mut spaced_provider =
            ProviderConfig::test("dsh-spaced", "DSH Spaced", HarnessType::Dsh);
        spaced_provider.options.command = spaced_dsh.to_string_lossy().into_owned();
        let spaced_snap = dsh_probe
            .verify_provider(&spaced_provider, &env, false)
            .await;
        assert_eq!(spaced_snap.status, ProviderStatus::Ready);
        assert!(spaced_snap.installed);
        assert_eq!(spaced_snap.version.as_deref(), Some("0.2.5"));
    }

    #[test]
    fn archive_hydration_preserves_tool_metadata_from_raw_jsonl() {
        let reg = test_registry();
        let temp = tempdir().expect("temp dir");
        let blobs = BlobStore::open(temp.path().join("blobs")).expect("open blob store");

        let make_candidate = |source: HarnessType, id: &str, path: &Path| ExternalChatCandidate {
            source,
            provider_type: source,
            backend_id: source.as_str().to_string(),
            external_chat_id: ExternalChatId::from(id),
            title: "Hydration test".to_string(),
            cwd: Some("/tmp/ws".to_string()),
            cwd_matches_workspace: true,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_001_000,
            message_count: Some(2),
            preview_snippet: None,
            model: None,
            git_branch: None,
            file_path: Some(path.to_string_lossy().into_owned()),
            file_size_bytes: None,
            matched_provider_ids: None,
            already_imported: false,
            existing_chat_id: None,
            existing_lifecycle: None,
            was_deleted: false,
            has_external_update: None,
        };

        // Antigravity JSONL: update_focus + call_mcp_tool through full hydrate_file_blocking.
        let ag_path = temp.path().join("ag_transcript_full.jsonl");

        fs::write(
            &ag_path,
            concat!(
                r#"{"role":"user","timestamp":"2026-04-01T12:00:00Z","text":"Check issues"}"#,
                "\n",
                r#"{"role":"assistant","timestamp":"2026-04-01T12:00:01Z","toolCalls":[{"id":"ag-focus","name":"update_focus","args":{"focus":"Auditing build"}},{"id":"ag-mcp","name":"call_mcp_tool","args":{"ServerName":"github","ToolName":"list_issues","Arguments":{"query":"gpui"}}}]}"#,
                "\n",
            ),
        )
        .expect("write ag jsonl");

        let ag_archive = harness_of(&reg, HarnessType::Antigravity)
            .archive()
            .expect("ag archive");
        let ag_items = ag_archive.hydrate_file_blocking(
            &make_candidate(HarnessType::Antigravity, "ag-meta", &ag_path),
            &blobs,
        );

        let ag_focus = ag_items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::ToolCall(tc) if tc.tool_call_id.as_str() == "ag-focus" => Some(tc),
                _ => None,
            })
            .expect("hydrated update_focus");
        assert!(ag_focus.is_internal_progress);
        assert_eq!(ag_focus.focus_label.as_deref(), Some("Auditing build"));

        let ag_mcp = ag_items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::ToolCall(tc) if tc.tool_call_id.as_str() == "ag-mcp" => Some(tc),
                _ => None,
            })
            .expect("hydrated call_mcp_tool");

        assert_eq!(
            ag_mcp.mcp_target,
            Some(McpToolTarget {
                server_name: "github".to_string(),
                tool_name: Some("list_issues".to_string()),
            })
        );
        assert_eq!(ag_mcp.input_summary.as_deref(), Some("gpui"));

        // Claude JSONL: Read image through full hydrate_file_blocking.
        let claude_path = temp.path().join("claude_session.jsonl");

        fs::write(
            &claude_path,
            concat!(
                r#"{"type":"user","cwd":"/tmp/ws","timestamp":"2026-04-01T12:00:00Z","message":{"role":"user","content":"Inspect chart"}}"#,
                "\n",
                r#"{"type":"assistant","cwd":"/tmp/ws","timestamp":"2026-04-01T12:00:01Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"cl-img","name":"Read","input":{"file_path":"/tmp/chart.png"}}]}}"#,
                "\n",
            ),
        )
        .expect("write claude jsonl");

        let claude_archive = harness_of(&reg, HarnessType::Claude)
            .archive()
            .expect("claude archive");
        let claude_items = claude_archive.hydrate_file_blocking(
            &make_candidate(HarnessType::Claude, "cl-meta", &claude_path),
            &blobs,
        );

        let claude_read = claude_items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::ToolCall(tc) if tc.tool_call_id.as_str() == "cl-img" => Some(tc),
                _ => None,
            })
            .expect("hydrated Read image");

        assert_eq!(
            claude_read.local_image_paths,
            Some(vec!["/tmp/chart.png".to_string()])
        );
        assert_eq!(claude_read.input_summary.as_deref(), Some("tmp/chart.png"));
    }

    #[tokio::test]
    async fn claude_pool_invalidation_keeps_scoped_quota_names_until_quota_cache_invalidated() {
        let harness = ClaudeHarness::new();
        let provider_id = ProviderId::from("claude-reconnect-test");

        update_scoped_limit_name_cache(
            harness.scoped_names(),
            &provider_id,
            true,
            ClaudeScopedLimitNames {
                overage_included: Some("Fable".to_string()),
            },
        );

        let info = json!({
            "rateLimitType": "seven_day_overage_included",
            "utilization": 0.42,
            "resetsAt": 1_800_000_000i64,
        });

        // Pool invalidation on session reconnect must preserve scoped quota window names.
        harness.runtime().invalidate_pool(Some(&provider_id)).await;

        let scoped_before = harness
            .scoped_names()
            .read()
            .get(&provider_id)
            .cloned()
            .unwrap_or_default();

        let after_pool_invalidation =
            normalize_claude_live_quota_update(&info, None, &scoped_before)
                .expect("scoped window update must survive pool invalidation");
        assert_eq!(after_pool_invalidation.windows.len(), 1);
        assert_eq!(after_pool_invalidation.windows[0].id, "seven_day_fable");

        // Quota cache invalidation on provider change clears the cached model mapping.
        harness
            .quota()
            .expect("claude quota")
            .invalidate_cache(Some(&provider_id));

        let scoped_after = harness
            .scoped_names()
            .read()
            .get(&provider_id)
            .cloned()
            .unwrap_or_default();

        assert!(
            normalize_claude_live_quota_update(&info, None, &scoped_after).is_none(),
            "quota cache invalidation must clear cached scoped names"
        );
    }
}
