//! Unified harness trait hierarchy and O(1) [`HarnessRegistry`] isolating concrete backends
//! from orchestration, UI, and storage layers.

pub use archive::{
    HarnessArchiveSpec, HarnessSessionArchive, ParsedExternalSummary, PreparedArchiveRoot,
};
pub use config::{
    CustomApiEnvSpec, HarnessConfigOps, apply_dir_field_env, default_is_runtime_config_equal,
    format_plain_async_question_replies, resolve_dot_dir_in_env,
    resolve_provider_home_dir_with_env,
};
pub use descriptor::{
    BuiltinProfileSpec, EffectiveHarnessMeta, HarnessCapabilities, HarnessDescriptor,
    HarnessTemplate, HarnessTemplateGroup, HarnessUiSpec, InstructionShimFile,
};
#[cfg(any(test, feature = "test-support"))]
pub use mock::{MockEventClient, MockHarness};
pub use quota::{
    HarnessQuota, NormalizedQuotaUpdate, QuotaProbeContext, QuotaProbeEnv, QuotaProbeOutcome,
};
pub use registry::{HarnessRegistry, HarnessRegistryInit};
pub use runtime::{
    ClientSpawnRequest, HarnessProbe, HarnessRuntime, MODEL_DISCOVERY_TIMEOUT,
    OnboardingDetectState, OnboardingHarnessCandidate, discover_models_via_spawned_client,
    discover_per_model_options_via_client,
};
pub use workspace::{
    DiscoveredExternalMcp, ExternalMcpOrigin, HarnessDiagnostics, HarnessWorkspaceIntegration,
    TrustWriteOutcome,
};

pub mod archive;
pub mod config;
pub mod descriptor;
#[cfg(any(test, feature = "test-support"))]
pub mod mock;
pub mod quota;
pub mod registry;
pub mod runtime;
pub mod workspace;

use nmd_protocol::provider::HarnessType;
use nmd_storage::provider::HarnessOptions;

/// Top-level facade implemented once per concrete agent harness backend.
///
/// Metadata and [`HarnessConfigOps`] methods are synchronous and free of I/O so GPUI render
/// paths can query them directly; optional capabilities return `Option<&dyn ...>`.
pub trait Harness: Send + Sync {
    /// Opaque 1-byte harness identifier used for O(1) registry indexing.
    fn ty(&self) -> HarnessType;

    /// Pure static metadata and UI schema descriptor.
    fn descriptor(&self) -> &'static HarnessDescriptor;

    /// Static capability matrix consolidating runtime, UI, rewind, and session flags.
    fn capabilities(&self) -> HarnessCapabilities;

    /// Static wizard template entries advertised by this harness.
    fn templates(&self) -> &'static [HarnessTemplate];

    /// Builds default [`HarnessOptions`] for this harness (and optional preset identifier).
    fn default_options(&self, preset: Option<&str>) -> HarnessOptions;

    /// Synchronous, zero-I/O configuration, environment, and option normalization operations.
    fn config_ops(&self) -> &dyn HarnessConfigOps;

    /// Asynchronous runtime handling client creation, model discovery, and internal pools.
    fn runtime(&self) -> &dyn HarnessRuntime;

    /// Asynchronous CLI verification and onboarding environment discovery.
    fn probe(&self) -> &dyn HarnessProbe;

    /// Optional subscription quota probing capability.
    fn quota(&self) -> Option<&dyn HarnessQuota> {
        None
    }

    /// Optional two-stage external session archive scanning, preview, and hydration capability.
    fn archive(&self) -> Option<&dyn HarnessSessionArchive> {
        None
    }

    /// Optional workspace folder trust and external MCP discovery capability.
    fn workspace(&self) -> Option<&dyn HarnessWorkspaceIntegration> {
        None
    }

    /// Optional background task log resolution and diagnostics capability.
    fn diagnostics(&self) -> Option<&dyn HarnessDiagnostics> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use nmd_base::FieldPatch;
    use nmd_base::id::ProviderId;
    use nmd_protocol::chat::AsyncQuestionAnswer;
    use nmd_protocol::provider::{HarnessType, ProviderApiProtocol};
    use nmd_storage::provider::{
        HarnessOptions, HarnessSettingKind, HarnessSettingSpec, ProviderAuthGuidanceTemplate,
        ProviderConfig,
    };
    use parking_lot::Mutex;
    use serde_json::Value;
    use tokio::sync::mpsc::error::TryRecvError;

    use super::*;
    use crate::agent_client::{
        AgentClient, LiveRateLimitEvent, ProviderTelemetryHandle, ProviderTelemetrySink,
    };

    const ALPHA_SETTINGS: &[HarnessSettingSpec] = &[
        HarnessSettingSpec {
            key: "liveFlag",
            label_i18n_key: "settings.live_flag",
            desc_i18n_key: None,
            kind: HarnessSettingKind::Toggle { default: false },
            requires_restart: false,
        },
        HarnessSettingSpec {
            key: "restartFlag",
            label_i18n_key: "settings.restart_flag",
            desc_i18n_key: None,
            kind: HarnessSettingKind::Toggle { default: false },
            requires_restart: true,
        },
        HarnessSettingSpec {
            key: "restartDefaultTrue",
            label_i18n_key: "settings.restart_default_true",
            desc_i18n_key: None,
            kind: HarnessSettingKind::Toggle { default: true },
            requires_restart: true,
        },
    ];

    const ACP_TEST_TEMPLATES: &[HarnessTemplate] = &[
        HarnessTemplate {
            ty: HarnessType::Acp,
            preset_id: Some("gemini-cli"),
            group: HarnessTemplateGroup::AcpPreset,
            label: "Gemini CLI",
            icon: "geminicli",
            default_command: "gemini",
            default_args: &["--acp"],
        },
        HarnessTemplate {
            ty: HarnessType::Acp,
            preset_id: Some("custom"),
            group: HarnessTemplateGroup::AcpPreset,
            label: "Custom",
            icon: "acp",
            default_command: "",
            default_args: &[],
        },
    ];

    const ALPHA_SHIMS: &[InstructionShimFile] = &[InstructionShimFile {
        filename: "SHIM.md",
        content: "@AGENTS.md\n",
    }];

    const ALPHA_DESC: HarnessDescriptor = HarnessDescriptor {
        ty: HarnessType::Claude,
        id_prefix: "alpha",
        display_name: "Alpha",
        profile_default_name: "Alpha Profile",
        default_icon: "alpha",
        default_accent_color: "#111111",
        default_command_hint: "alpha",
        builtin_default_profile: Some(BuiltinProfileSpec {
            id: "alpha",
            sort_order: 2,
            is_default: false,
        }),
        ui: HarnessUiSpec::native(None, ALPHA_SETTINGS),
        auth_guidance: ProviderAuthGuidanceTemplate {
            default_binary: Some("alpha"),
            login_subcommand: Some("auth login"),
            api_key_env_var: Some("ALPHA_API_KEY"),
            custom_hint_i18n_key: None,
        },
        quick_env_presets: &[],
        silent_probe_env: &[("ALPHA_NO_UPDATE", "1")],
        instruction_shims: ALPHA_SHIMS,
    };

    const BETA_DESC: HarnessDescriptor = HarnessDescriptor {
        ty: HarnessType::Antigravity,
        id_prefix: "beta",
        display_name: "Beta",
        profile_default_name: "Beta Profile",
        default_icon: "beta",
        default_accent_color: "#222222",
        default_command_hint: "beta",
        builtin_default_profile: Some(BuiltinProfileSpec {
            id: "beta",
            sort_order: 0,
            is_default: true,
        }),
        ui: HarnessUiSpec::native(None, &[]),
        auth_guidance: ProviderAuthGuidanceTemplate {
            default_binary: None,
            login_subcommand: None,
            api_key_env_var: None,
            custom_hint_i18n_key: Some("auth.beta_hint"),
        },
        quick_env_presets: &[],
        silent_probe_env: &[("ALPHA_NO_UPDATE", "1"), ("BETA_SILENT", "true")],
        instruction_shims: ALPHA_SHIMS,
    };

    struct TestWorkspace(&'static [&'static str]);

    impl HarnessWorkspaceIntegration for TestWorkspace {
        fn sensitive_repo_paths(&self) -> &'static [&'static str] {
            self.0
        }
    }

    struct RecordingTelemetrySink {
        updates: Mutex<Vec<(ProviderId, NormalizedQuotaUpdate)>>,
    }

    impl ProviderTelemetrySink for RecordingTelemetrySink {
        fn record_live_rate_limit(&self, _provider_id: ProviderId, _event: LiveRateLimitEvent) {}

        fn record_live_quota(&self, provider_id: ProviderId, update: NormalizedQuotaUpdate) {
            self.updates.lock().push((provider_id, update));
        }
    }

    fn make_provider(id: &str, ty: HarnessType) -> ProviderConfig {
        ProviderConfig {
            id: ProviderId::from(id),
            name: String::new(),
            icon: "alpha".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: HarnessOptions::default_for(ty),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        }
    }

    #[test]
    fn registry_indexes_harnesses_and_deduplicates_collected_metadata() {
        let alpha = Arc::new(
            MockHarness::new(HarnessType::Claude)
                .with_descriptor(&ALPHA_DESC)
                .with_extra_path_search_dirs(vec![
                    PathBuf::from("/shared/bin"),
                    PathBuf::from("/alpha/bin"),
                ])
                .with_custom_api_spec(CustomApiEnvSpec {
                    endpoint_env: Some("ALPHA_BASE_URL"),
                    api_key_env: Some("ALPHA_API_KEY"),
                    extra_api_key_envs: &["ALPHA_EXTRA_KEY"],
                    bearer_token_envs: &["ALPHA_BEARER"],
                    default_protocol: ProviderApiProtocol::Anthropic,
                    ..CustomApiEnvSpec::default()
                })
                .with_workspace(Arc::new(TestWorkspace(&[
                    ".alpha/settings.json",
                    ".mcp.json",
                ]))),
        );

        let beta = Arc::new(
            MockHarness::new(HarnessType::Antigravity)
                .with_descriptor(&BETA_DESC)
                .with_extra_path_search_dirs(vec![
                    PathBuf::from("/shared/bin"),
                    PathBuf::from("/beta/bin"),
                ])
                .with_workspace(Arc::new(TestWorkspace(&[
                    ".mcp.json",
                    ".beta/settings.json",
                ]))),
        );

        let registry = HarnessRegistry::from_harnesses(vec![alpha, beta]);

        assert_eq!(registry.len(), 2);
        assert!(registry.get(HarnessType::Claude).is_some());
        assert!(registry.get(HarnessType::Antigravity).is_some());
        assert!(registry.get(HarnessType::Codex).is_none());

        let builtins = registry.default_builtin_providers();
        assert_eq!(builtins.len(), 2);
        assert_eq!(builtins[0].id.as_str(), "beta");
        assert_eq!(builtins[1].id.as_str(), "alpha");
        assert_eq!(
            registry
                .default_provider_id()
                .as_ref()
                .map(ProviderId::as_str),
            Some("beta")
        );

        assert_eq!(
            registry.collect_extra_path_search_dirs(Path::new("/home/dev"), "macos"),
            vec![
                PathBuf::from("/shared/bin"),
                PathBuf::from("/alpha/bin"),
                PathBuf::from("/beta/bin"),
            ]
        );
        assert_eq!(
            registry.collect_sensitive_repo_paths(),
            vec![".alpha/settings.json", ".mcp.json", ".beta/settings.json"]
        );
        assert_eq!(registry.collect_instruction_shims(), ALPHA_SHIMS);
        assert_eq!(
            registry.collect_silent_probe_env(),
            vec![("ALPHA_NO_UPDATE", "1"), ("BETA_SILENT", "true")]
        );
        assert_eq!(
            registry.protocol_api_key_env_names(ProviderApiProtocol::Anthropic),
            vec!["ALPHA_API_KEY", "ALPHA_EXTRA_KEY"]
        );
        assert_eq!(
            registry.protocol_bearer_token_env_names(ProviderApiProtocol::Anthropic),
            vec!["ALPHA_BEARER"]
        );

        let mut prov = make_provider("p-alpha", HarnessType::Claude);
        prov.options.command = "/opt/my alpha/bin".to_string();
        let guidance = registry.resolve_auth_guidance(Some(&prov), None);
        assert_eq!(guidance.provider_name, "Alpha");
        assert_eq!(
            guidance.login_command.as_deref(),
            Some("\"/opt/my alpha/bin\" auth login")
        );
        assert_eq!(guidance.env_var_hint, Some("ALPHA_API_KEY"));
    }

    #[test]
    fn default_runtime_config_equal_respects_requires_restart_metadata() {
        let base = make_provider("p-alpha", HarnessType::Claude);
        let mut live_toggled = base.clone();
        live_toggled
            .options
            .extensions
            .insert("liveFlag".to_string(), Value::Bool(true));

        assert!(default_is_runtime_config_equal(
            &ALPHA_DESC,
            &base,
            &live_toggled
        ));

        let mut restart_toggled = base.clone();
        restart_toggled
            .options
            .extensions
            .insert("restartFlag".to_string(), Value::Bool(true));

        assert!(!default_is_runtime_config_equal(
            &ALPHA_DESC,
            &base,
            &restart_toggled
        ));

        let mut explicit_default_false = base.clone();
        explicit_default_false
            .options
            .extensions
            .insert("restartFlag".to_string(), Value::Bool(false));

        assert!(default_is_runtime_config_equal(
            &ALPHA_DESC,
            &base,
            &explicit_default_false
        ));

        let mut explicit_default_true = base.clone();
        explicit_default_true
            .options
            .extensions
            .insert("restartDefaultTrue".to_string(), Value::Bool(true));

        assert!(default_is_runtime_config_equal(
            &ALPHA_DESC,
            &base,
            &explicit_default_true
        ));

        let mut disabled_default_true = base.clone();
        disabled_default_true
            .options
            .extensions
            .insert("restartDefaultTrue".to_string(), Value::Bool(false));

        assert!(!default_is_runtime_config_equal(
            &ALPHA_DESC,
            &base,
            &disabled_default_true
        ));
    }

    #[test]
    fn registry_scans_template_presets_for_protocol_env_names() {
        let acp = Arc::new(
            MockHarness::new(HarnessType::Acp)
                .with_templates(ACP_TEST_TEMPLATES)
                .with_custom_api_spec_fn(|opts| {
                    if opts.preset.as_deref() == Some("gemini-cli") {
                        CustomApiEnvSpec {
                            endpoint_env: Some("GOOGLE_GEMINI_BASE_URL"),
                            api_key_env: Some("GEMINI_API_KEY"),
                            extra_api_key_envs: &["GOOGLE_API_KEY"],
                            default_protocol: ProviderApiProtocol::Gemini,
                            ..CustomApiEnvSpec::default()
                        }
                    } else {
                        CustomApiEnvSpec::default()
                    }
                }),
        );

        let registry = HarnessRegistry::from_harnesses(vec![acp]);

        assert_eq!(
            registry.protocol_api_key_env_names(ProviderApiProtocol::Gemini),
            vec!["GEMINI_API_KEY", "GOOGLE_API_KEY"]
        );
        assert_eq!(
            registry.protocol_api_key_env_names(ProviderApiProtocol::OpenAi),
            vec!["OPENAI_API_KEY"]
        );
    }

    #[test]
    fn plain_async_question_reply_formatter_and_telemetry_sink_work() {
        let replies = vec![
            AsyncQuestionAnswer {
                source_message_id: "m1".to_string(),
                question_index: 0,
                question: "Target OS?".to_string(),
                answer: "macOS".to_string(),
            },
            AsyncQuestionAnswer {
                source_message_id: "m1".to_string(),
                question_index: 1,
                question: String::new(),
                answer: "Proceed".to_string(),
            },
        ];

        assert_eq!(
            format_plain_async_question_replies(&replies),
            "Target OS?\nmacOS\n\nProceed"
        );

        let sink = Arc::new(RecordingTelemetrySink {
            updates: Mutex::new(Vec::new()),
        });
        let handle = ProviderTelemetryHandle::new(ProviderId::from("p1"), sink.clone());

        let update = NormalizedQuotaUpdate {
            harness_type: HarnessType::Claude,
            windows: Vec::new(),
            extra_usage: FieldPatch::Unchanged,
            plan_type: Some("pro".to_string()),
            email: None,
            require_display_data: false,
        };
        handle.record_live_quota(update.clone());

        let recorded = sink.updates.lock();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0.as_str(), "p1");
        assert_eq!(recorded[0].1, update);
    }

    #[tokio::test]
    async fn registry_propagates_pool_invalidation_shutdown_and_mock_client_quota_probe() {
        let h1 = Arc::new(MockHarness::new(HarnessType::Claude));
        let h2 = Arc::new(MockHarness::new(HarnessType::Codex));
        let registry = HarnessRegistry::from_harnesses(vec![h1.clone(), h2.clone()]);

        let target_id = ProviderId::from("p1");
        registry.invalidate_all_pools(Some(&target_id)).await;
        registry.shutdown_all().await;

        assert_eq!(h1.invalidate_calls(), 1);
        assert_eq!(h2.invalidate_calls(), 1);
        assert_eq!(h1.shutdown_calls(), 1);
        assert_eq!(h2.shutdown_calls(), 1);

        let req = ClientSpawnRequest {
            provider: make_provider("p1", HarnessType::Claude),
            cwd: PathBuf::from("/tmp"),
            additional_dirs: Vec::new(),
            env_overrides: Default::default(),
            unset_env: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_bridge_binary: None,
            debug_log_path: None,
            discovered_models: Vec::new(),
            telemetry: None,
        };

        let (client, mut rx) = h1.runtime().spawn_client(req).await.expect("spawn mock");
        assert_eq!(h1.spawn_calls(), 1);
        assert_eq!(
            h1.default_options(Some("gemini-cli")).preset.as_deref(),
            Some("gemini-cli")
        );
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(
            AgentClient::probe_live_quota(client.as_ref())
                .await
                .is_none()
        );

        client.close().await;
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    }
}
