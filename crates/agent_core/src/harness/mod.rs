//! Unified harness trait hierarchy and O(1) [`HarnessRegistry`] isolating concrete backends
//! from orchestration, UI, and storage layers.

pub use archive::{
    HarnessArchiveSpec, HarnessSessionArchive, ParsedExternalSummary, PreparedArchiveRoot,
};
pub use config::{
    CustomApiEnvSpec, HarnessConfigOps, ProviderLaunchSpec, apply_dir_field_env,
    default_is_runtime_config_equal, format_plain_async_question_replies, resolve_dot_dir_in_env,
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
pub use registry::{HarnessRegistry, HarnessRegistryInit, ResolvedAuthGuidance};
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

    /// Optional two-stage external session archive scanning, preview, and full loading capability.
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

    use nmd_base::id::ProviderId;
    use nmd_protocol::provider::HarnessType;
    use nmd_storage::provider::{
        HarnessOptions, HarnessSettingKind, HarnessSettingSpec, ProviderAuthGuidanceTemplate,
        ProviderConfig,
    };
    use serde_json::Value;

    use super::*;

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
}
