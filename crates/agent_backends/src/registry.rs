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
    use std::collections::{BTreeMap, HashMap};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;
    use std::{fs, slice};

    use nmd_agent_core::harness::OnboardingDetectState;
    use nmd_agent_core::jsonl::read_file_watermark;
    use nmd_base::id::{BackgroundTaskId, ExternalChatId, ProviderId};
    use nmd_protocol::chat::{
        AsyncQuestionAnswer, BackgroundTask, ConfigOptionPresentation, ConfigSelectOption,
        McpToolTarget, TranscriptItem,
    };
    use nmd_protocol::provider::{HarnessType, ProviderApiProtocol, ProviderStatus};
    use nmd_protocol::workspace::ExternalChatCandidate;
    use nmd_storage::blob_store::BlobStore;
    use nmd_storage::provider::{
        BUILTIN_ANTIGRAVITY_PROVIDER_ID, HarnessOptions, ProviderApiConfig, ProviderConfig,
        ProviderModelSettings,
    };
    use parking_lot::RwLock;
    use rusqlite::{Connection, params};
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::claude::config::ClaudeConfigOps;
    use crate::claude::descriptor::CLAUDE_DESCRIPTOR;
    use crate::claude::normalize::{
        ClaudeConfigSnapshot, ClaudeModelDescriptor, build_claude_config_options,
    };
    use crate::claude::quota::{
        ClaudeScopedLimitNames, normalize_claude_live_quota_update, update_scoped_limit_name_cache,
    };
    use crate::codex::config::{CodexConfigOps, decode_codex_async_question_replies};
    use crate::codex::descriptor::CODEX_DESCRIPTOR;
    use crate::shared::archive_helpers::resolve_provider_scan_roots;
    use crate::shared::probe_helpers::split_command_for_probe;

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
    fn registry_aggregates_paths_shims_probe_env_and_protocol_envs() {
        let reg = test_registry();

        let mac_dirs = reg.collect_extra_path_search_dirs(Path::new("/Users/alice"), "macos");
        assert_eq!(mac_dirs.len(), 3);
        assert!(
            mac_dirs
                .iter()
                .any(|dir| dir.ends_with("Application Support/Antigravity/bin"))
        );

        let linux_dirs = reg.collect_extra_path_search_dirs(Path::new("/home/alice"), "linux");
        assert_eq!(linux_dirs.len(), 2);

        let sensitive = reg.collect_sensitive_repo_paths();

        for expected in [
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".codex/config.toml",
            ".codex/hooks.json",
            ".gemini/settings.json",
            ".gemini/antigravity/settings.json",
        ] {
            assert!(sensitive.contains(&expected), "missing {expected}");
        }

        let shims = reg.collect_instruction_shims();
        assert_eq!(shims.len(), 1);
        assert_eq!(shims[0].filename, "CLAUDE.md");
        assert_eq!(shims[0].content, "@AGENTS.md\n");

        let silent_env = reg.collect_silent_probe_env();
        assert!(silent_env.contains(&("AGY_CLI_DISABLE_AUTO_UPDATE", "true")));

        let gemini_keys = reg.protocol_api_key_env_names(ProviderApiProtocol::Gemini);
        assert!(gemini_keys.contains(&"GEMINI_API_KEY"));
        assert!(gemini_keys.contains(&"GOOGLE_API_KEY"));

        let anthropic_bearer = reg.protocol_bearer_token_env_names(ProviderApiProtocol::Anthropic);
        assert!(anthropic_bearer.contains(&"ANTHROPIC_AUTH_TOKEN"));
    }

    #[test]
    fn capability_matrix_and_optional_facades_match_each_harness() {
        let reg = test_registry();

        for ty in [
            HarnessType::Antigravity,
            HarnessType::Claude,
            HarnessType::Codex,
        ] {
            assert!(harness_of(&reg, ty).quota().is_some());
            assert!(harness_of(&reg, ty).archive().is_some());
            assert!(harness_of(&reg, ty).workspace().is_some());
        }

        assert!(harness_of(&reg, HarnessType::Dsh).quota().is_none());
        assert!(harness_of(&reg, HarnessType::Dsh).archive().is_none());
        assert!(harness_of(&reg, HarnessType::Dsh).workspace().is_none());

        assert!(harness_of(&reg, HarnessType::Acp).quota().is_none());
        assert!(harness_of(&reg, HarnessType::Acp).archive().is_none());
        assert!(harness_of(&reg, HarnessType::Acp).workspace().is_some());

        assert!(
            harness_of(&reg, HarnessType::Antigravity)
                .diagnostics()
                .is_some()
        );
        assert!(
            harness_of(&reg, HarnessType::Claude)
                .diagnostics()
                .is_none()
        );
        assert!(harness_of(&reg, HarnessType::Codex).diagnostics().is_none());
        assert!(harness_of(&reg, HarnessType::Dsh).diagnostics().is_none());
        assert!(harness_of(&reg, HarnessType::Acp).diagnostics().is_none());

        assert_eq!(
            harness_of(&reg, HarnessType::Antigravity)
                .quota()
                .expect("antigravity quota")
                .min_probe_timeout(),
            Duration::from_secs(25)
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
    fn workspace_trust_mcp_discovery_diagnostics_and_sqlite_archive_work_through_registry() {
        let reg = test_registry();
        let temp = tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let ws = temp.path().join("workspace");
        fs::create_dir_all(&home).expect("home");
        fs::create_dir_all(&ws).expect("workspace");

        let mut env = BTreeMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "USERPROFILE".to_string(),
            home.to_string_lossy().into_owned(),
        );

        // Codex trust + MCP TOML discovery.
        let codex_ws = harness_of(&reg, HarnessType::Codex)
            .workspace()
            .expect("codex workspace");
        codex_ws
            .grant_workspace_trust_blocking(&ws, &env)
            .expect("codex trust");
        let codex_toml = fs::read_to_string(home.join(".codex").join("config.toml"))
            .expect("read codex config.toml");
        assert!(codex_toml.contains("trust_level = \"trusted\""));

        fs::write(
            home.join(".codex").join("config.toml"),
            format!("{codex_toml}\n[mcp_servers.alpha]\ncommand = \"npx\"\nargs = [\"-y\", \"@mcp/a\"]\n"),
        )
        .expect("write codex mcp");

        let codex_mcps = codex_ws.discover_external_mcp_blocking(Some(&ws), &env);
        assert_eq!(codex_mcps.len(), 1);
        assert_eq!(codex_mcps[0].origin.key, "codex-global");
        assert_eq!(codex_mcps[0].servers[0].name, "alpha");

        // Claude trust + global MCP discovery.
        let claude_json = home.join(".claude.json");

        fs::write(
            &claude_json,
            r#"{"mcpServers":{"beta":{"command":"node","args":["s.js"]}}}"#,
        )
        .expect("write claude json");

        let claude_ws = harness_of(&reg, HarnessType::Claude)
            .workspace()
            .expect("claude workspace");
        claude_ws
            .grant_workspace_trust_blocking(&ws, &env)
            .expect("claude trust");
        let updated_claude = fs::read_to_string(&claude_json).expect("read claude json");
        assert!(updated_claude.contains("hasTrustDialogAccepted"));
        let claude_mcps = claude_ws.discover_external_mcp_blocking(Some(&ws), &env);
        assert_eq!(claude_mcps.len(), 1);
        assert_eq!(claude_mcps[0].origin.key, "claude-global");
        assert_eq!(claude_mcps[0].servers[0].name, "beta");

        // ACP Cursor MCP discovery.
        fs::create_dir_all(ws.join(".cursor")).expect("cursor dir");

        fs::write(
            ws.join(".cursor").join("mcp.json"),
            r#"{"mcpServers":{"gamma":{"command":"uvx","args":["tool"]}}}"#,
        )
        .expect("write cursor mcp");

        let acp_ws = harness_of(&reg, HarnessType::Acp)
            .workspace()
            .expect("acp workspace");
        let acp_mcps = acp_ws.discover_external_mcp_blocking(Some(&ws), &env);
        assert_eq!(acp_mcps.len(), 1);
        assert_eq!(acp_mcps[0].origin.key, "cursor-workspace");
        assert_eq!(acp_mcps[0].servers[0].name, "gamma");

        // Antigravity trust + diagnostics + SQLite conversation_summaries.db synthetic summaries.
        let ag_root = home.join(".gemini").join("antigravity-cli");
        let ag_ws = harness_of(&reg, HarnessType::Antigravity)
            .workspace()
            .expect("ag workspace");
        ag_ws
            .grant_workspace_trust_blocking(&ws, &env)
            .expect("ag trust");
        let ag_settings =
            fs::read_to_string(ag_root.join("settings.json")).expect("read ag settings");
        assert!(ag_settings.contains("trustedWorkspaces"));

        let task_log_dir = ag_root
            .join("brain")
            .join("conv-42")
            .join(".system_generated")
            .join("tasks");
        fs::create_dir_all(&task_log_dir).expect("task log dir");
        let expected_log = task_log_dir.join("bg-1.log");
        fs::write(&expected_log, "ok\n").expect("write log");

        let task = BackgroundTask {
            task_id: BackgroundTaskId::from("conv-42/bg-1"),
            ..BackgroundTask::default()
        };
        let resolved_log = harness_of(&reg, HarnessType::Antigravity)
            .diagnostics()
            .expect("ag diagnostics")
            .resolve_background_task_log_blocking(&task, Some("conv-42"), &env);
        assert_eq!(resolved_log.as_deref(), Some(expected_log.as_path()));

        fs::create_dir_all(ag_root.join("conversations")).expect("conversations dir");
        fs::write(ag_root.join("conversations").join("desktop-conv.pb"), b"pb").expect("write pb");
        let db_path = ag_root.join("conversation_summaries.db");
        let conn = Connection::open(&db_path).expect("open summary db");

        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                preview TEXT NOT NULL,
                step_count INTEGER NOT NULL,
                last_modified_time TEXT NOT NULL,
                workspace_uris TEXT NOT NULL,
                parent_conversation_id TEXT NOT NULL,
                nesting_depth INTEGER NOT NULL
            );",
        )
        .expect("create table");

        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                "desktop-conv",
                "Desktop Chat",
                "Hello world",
                3_i64,
                "2026-04-01T12:00:00Z",
                r#"["file:///tmp/ws"]"#,
                "",
                0_i64
            ],
        )
        .expect("insert row");

        drop(conn);

        let ag_archive = harness_of(&reg, HarnessType::Antigravity)
            .archive()
            .expect("ag archive");
        let roots = ag_archive.discover_roots_blocking(&[], Some(&[ag_root]), 50);
        assert_eq!(roots.len(), 1);
        let synthetic = roots[0].synthetic_summaries();
        assert_eq!(synthetic.len(), 1);
        assert_eq!(synthetic[0].external_chat_id.as_str(), "desktop-conv");
        assert_eq!(synthetic[0].title, "Desktop Chat");
    }

    #[test]
    fn claude_scoped_limit_cache_sets_preserves_and_clears_on_usage_response() {
        let cache = Arc::new(RwLock::new(HashMap::new()));
        let provider_id = ProviderId::from("claude");

        update_scoped_limit_name_cache(
            &cache,
            &provider_id,
            true,
            ClaudeScopedLimitNames {
                overage_included: Some("Fable".to_string()),
            },
        );

        let event = json!({
            "rateLimitType": "seven_day_overage_included",
            "utilization": 0.42,
            "resetsAt": 1_800_000_000_i64,
        });

        let cached_scoped = cache.read().get(&provider_id).cloned().unwrap_or_default();

        let update = normalize_claude_live_quota_update(&event, None, &cached_scoped)
            .expect("resolved scoped window");
        assert_eq!(update.windows.len(), 1);
        assert_eq!(update.windows[0].id, "seven_day_fable");

        // A probe without a usage response keeps the existing cache entry.
        update_scoped_limit_name_cache(
            &cache,
            &provider_id,
            false,
            ClaudeScopedLimitNames::default(),
        );

        assert_eq!(
            cache
                .read()
                .get(&provider_id)
                .and_then(|s| s.overage_included.as_deref()),
            Some("Fable")
        );

        // A usage response without model_scoped clears stale entries.
        update_scoped_limit_name_cache(
            &cache,
            &provider_id,
            true,
            ClaudeScopedLimitNames::default(),
        );

        assert!(cache.read().get(&provider_id).is_none());
    }

    #[test]
    fn claude_native_thinking_option_sets_presentation_metadata() {
        let snapshot = ClaudeConfigSnapshot {
            permission_mode: "default".to_string(),
            models: vec![ClaudeModelDescriptor {
                value: "claude-sonnet-4-6".to_string(),
                display_name: "Sonnet 4.6".to_string(),
                description: None,
                supported_efforts: vec!["medium".to_string()],
                supports_adaptive_thinking: true,
            }],
            current_model: Some("claude-sonnet-4-6".to_string()),
            current_effort: Some("medium".to_string()),
            fast_mode: false,
            thinking_enabled: true,
            allow_bypass_permissions: false,
        };

        let options = build_claude_config_options(&snapshot);
        let thinking = options
            .iter()
            .find(|opt| opt.id == "thinking")
            .expect("thinking option");

        assert_eq!(
            thinking.presentation,
            Some(ConfigOptionPresentation {
                show_in_summary_pill: false,
                hide_summary_when_default: false,
            })
        );
    }

    #[test]
    fn resolve_provider_scan_roots_preserves_defaults_custom_dirs_and_override_ids() {
        let temp = tempdir().expect("temp dir");
        let custom_dir = temp.path().join("custom-codex");
        let override_dir = temp.path().join("override-codex");
        fs::create_dir_all(&custom_dir).expect("custom dir");
        fs::create_dir_all(&override_dir).expect("override dir");

        // Scenario 1: empty provider slice still discovers the host default directory.
        let empty_roots =
            resolve_provider_scan_roots(&CODEX_DESCRIPTOR, &CodexConfigOps, &[], None);
        assert_eq!(empty_roots.len(), 1);
        assert!(empty_roots[0].provider_ids.is_empty());

        // Scenario 2: custom config_dir yields both the custom directory and the host default.
        let mut custom_provider =
            ProviderConfig::test("codex-work", "Codex Work", HarnessType::Codex);
        custom_provider.options.config_dir = custom_dir.to_string_lossy().into_owned();

        let custom_roots = resolve_provider_scan_roots(
            &CODEX_DESCRIPTOR,
            &CodexConfigOps,
            slice::from_ref(&custom_provider),
            None,
        );
        assert_eq!(custom_roots.len(), 2);
        assert_eq!(custom_roots[0].path, custom_dir);
        assert_eq!(
            custom_roots[0].provider_ids,
            vec![ProviderId::from("codex-work")]
        );

        // Scenario 3: explicit override preserves matching provider IDs.
        let claude_provider = ProviderConfig::test("claude-1", "Claude", HarnessType::Claude);

        let override_roots = resolve_provider_scan_roots(
            &CODEX_DESCRIPTOR,
            &CodexConfigOps,
            &[custom_provider, claude_provider],
            Some(slice::from_ref(&override_dir)),
        );
        assert_eq!(override_roots.len(), 1);
        assert_eq!(override_roots[0].path, override_dir);
        assert_eq!(
            override_roots[0].provider_ids,
            vec![ProviderId::from("codex-work")]
        );

        let claude_empty =
            resolve_provider_scan_roots(&CLAUDE_DESCRIPTOR, &ClaudeConfigOps, &[], None);
        assert_eq!(claude_empty.len(), 1);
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

    #[test]
    fn claude_and_codex_bounded_summary_scans_retain_late_cwd_and_id() {
        let reg = test_registry();
        let temp = tempdir().expect("temp dir");
        let padding = "x".repeat(70 * 1024);

        // Claude large JSONL where the first user line has no cwd and a later line supplies cwd.
        let claude_root = temp.path().join("claude-home");
        let claude_proj = claude_root.join("projects").join("proj-a");
        fs::create_dir_all(&claude_proj).expect("claude proj");
        let claude_file = claude_proj.join("session-late-cwd.jsonl");

        let claude_body = format!(
            concat!(
                r#"{{"type":"user","timestamp":"2026-04-01T12:00:00Z","message":{{"role":"user","content":"First prompt"}}}}"#,
                "\n",
                r#"{{"type":"assistant","timestamp":"2026-04-01T12:00:01Z","message":{{"role":"assistant","model":"claude-sonnet-4-6","content":[{{"type":"text","text":"Reply"}}]}}}}"#,
                "\n",
                r#"{{"type":"user","cwd":"/workspace/claude-repo","timestamp":"2026-04-01T12:00:02Z","message":{{"role":"user","content":"Second prompt"}}}}"#,
                "\n",
                r#"{{"type":"assistant","timestamp":"2026-04-01T12:00:03Z","message":{{"role":"assistant","content":[{{"type":"text","text":"{pad}"}}]}}}}"#,
                "\n"
            ),
            pad = padding,
        );
        fs::write(&claude_file, claude_body).expect("write claude file");

        let claude_archive = harness_of(&reg, HarnessType::Claude)
            .archive()
            .expect("claude archive");
        let claude_roots =
            claude_archive.discover_roots_blocking(&[], Some(slice::from_ref(&claude_root)), 10);

        let claude_wm = read_file_watermark(&claude_file).expect("claude wm");
        let claude_summary = claude_roots[0]
            .parse_summary_blocking(&claude_file, claude_wm)
            .expect("claude summary");
        assert_eq!(
            claude_summary.cwd.as_deref(),
            Some("/workspace/claude-repo")
        );

        // Codex large JSONL where session_meta (supplying id + cwd) follows the first user message.
        let codex_root = temp.path().join("codex-home");
        let codex_sessions = codex_root.join("sessions");
        fs::create_dir_all(&codex_sessions).expect("codex sessions");
        let codex_file = codex_sessions.join("rollout-fallback-name.jsonl");

        let codex_body = format!(
            concat!(
                r#"{{"timestamp":"2026-04-01T12:00:00Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"Codex prompt"}}]}}}}"#,
                "\n",
                r#"{{"timestamp":"2026-04-01T12:00:01Z","type":"turn_context","payload":{{"model":"gpt-5.4"}}}}"#,
                "\n",
                r#"{{"timestamp":"2026-04-01T12:00:02Z","type":"session_meta","payload":{{"id":"thread-explicit-999","cwd":"/workspace/codex-repo"}}}}"#,
                "\n",
                r#"{{"timestamp":"2026-04-01T12:00:03Z","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"{pad}"}}]}}}}"#,
                "\n"
            ),
            pad = padding,
        );
        fs::write(&codex_file, codex_body).expect("write codex file");

        let codex_archive = harness_of(&reg, HarnessType::Codex)
            .archive()
            .expect("codex archive");
        let codex_roots =
            codex_archive.discover_roots_blocking(&[], Some(slice::from_ref(&codex_root)), 10);
        let codex_wm = read_file_watermark(&codex_file).expect("codex wm");
        let codex_summary = codex_roots[0]
            .parse_summary_blocking(&codex_file, codex_wm)
            .expect("codex summary");

        assert_eq!(codex_summary.cwd.as_deref(), Some("/workspace/codex-repo"));
        assert_eq!(
            codex_summary.external_chat_id.as_str(),
            "thread-explicit-999"
        );
    }

    #[test]
    fn split_command_for_probe_parses_args_with_slashes_and_direct_file_paths() {
        assert_eq!(
            split_command_for_probe("npx @scope/package"),
            ("npx".to_string(), vec!["@scope/package".to_string()])
        );
        assert_eq!(
            split_command_for_probe("/usr/local/bin/agent --flag"),
            (
                "/usr/local/bin/agent".to_string(),
                vec!["--flag".to_string()]
            )
        );

        let temp = tempdir().expect("temp dir");
        let spaced_dir = temp.path().join("my tools");
        fs::create_dir_all(&spaced_dir).expect("spaced dir");
        let direct_bin = spaced_dir.join("agent-cli");
        fs::write(&direct_bin, "#!/bin/sh\necho 1.0.0\n").expect("write bin");
        let direct_str = direct_bin.to_string_lossy().into_owned();
        assert_eq!(
            split_command_for_probe(&direct_str),
            (direct_str, Vec::new())
        );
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

    #[test]
    fn acp_templates_are_single_metadata_source_for_all_eleven_presets() {
        let reg = test_registry();
        let acp = harness_of(&reg, HarnessType::Acp);
        let templates = acp.templates();
        assert_eq!(templates.len(), 11);

        let ops = acp.config_ops();

        for tpl in templates {
            let preset_id = tpl.preset_id.expect("acp template preset_id");
            let opts = acp.default_options(Some(preset_id));
            assert_eq!(opts.preset.as_deref(), Some(preset_id));
            assert_eq!(opts.command, tpl.default_command);

            let expected_args: Vec<String> =
                tpl.default_args.iter().map(|a| (*a).to_string()).collect();
            assert_eq!(opts.args, expected_args);

            let spec = ops.build_launch_spec(&opts);
            assert_eq!(spec.command, tpl.default_command);
            assert_eq!(spec.args, expected_args);

            let meta = ops.effective_preset_meta(&opts);

            if preset_id == "custom" {
                assert_eq!(meta.display_name, "ACP");
                assert_eq!(meta.default_icon, "acp");
                assert_eq!(meta.default_command_hint, "command");
            } else {
                assert_eq!(meta.display_name, tpl.label);
                assert_eq!(meta.default_icon, tpl.icon);
                assert_eq!(meta.default_command_hint, tpl.default_command);
            }
        }

        let gemini_opts = acp.default_options(Some("gemini-cli"));
        let gemini_api = ops.custom_api_spec(&gemini_opts);
        assert_eq!(gemini_api.default_protocol, ProviderApiProtocol::Gemini);
        assert_eq!(gemini_api.api_key_env, Some("GEMINI_API_KEY"));
    }
}
