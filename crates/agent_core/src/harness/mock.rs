//! Configurable in-memory [`Harness`] implementation for unit tests without backend dependencies.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nmd_base::id::ProviderId;
use nmd_protocol::chat::{AsyncQuestionAnswer, ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::{
    DiscoveredProviderModel, HarnessType, ProviderStatus, ProviderStatusSnapshot,
};
use nmd_storage::provider::{HarnessOptions, ProviderAuthGuidanceTemplate, ProviderConfig};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::agent_client::{BoxFuture, ClientEvent, ClientSessionPolicy, SharedAgentClient};
use crate::error::ChatError;
use crate::harness::Harness;
use crate::harness::archive::HarnessSessionArchive;
use crate::harness::config::{
    CustomApiEnvSpec, HarnessConfigOps, ProviderLaunchSpec, apply_dir_field_env,
    default_is_runtime_config_equal, format_plain_async_question_replies, resolve_dot_dir_in_env,
};
use crate::harness::descriptor::{
    BuiltinProfileSpec, EffectiveHarnessMeta, HarnessCapabilities, HarnessDescriptor,
    HarnessTemplate, HarnessUiSpec,
};
use crate::harness::quota::HarnessQuota;
use crate::harness::registry::HarnessRegistry;
use crate::harness::runtime::{
    ClientSpawnRequest, HarnessProbe, HarnessRuntime, OnboardingHarnessCandidate,
};
use crate::harness::workspace::{HarnessDiagnostics, HarnessWorkspaceIntegration};
use crate::test_support::TestAgentClient;
use crate::time::now_ms;

type SpawnClientFn = dyn Fn(
        ClientSpawnRequest,
    ) -> BoxFuture<
        'static,
        Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>,
    > + Send
    + Sync;

type DiscoverModelsFn = dyn Fn(ClientSpawnRequest) -> BoxFuture<'static, Result<Vec<DiscoveredProviderModel>, ChatError>>
    + Send
    + Sync;

type VerifyProviderFn = dyn Fn(&ProviderConfig, &BTreeMap<String, String>, bool) -> ProviderStatusSnapshot
    + Send
    + Sync;

type AutoAllowMcpFn = dyn Fn(&HarnessOptions) -> bool + Send + Sync;

type CustomApiSpecFn = dyn Fn(&HarnessOptions) -> CustomApiEnvSpec + Send + Sync;

type EncodeAsyncQuestionReplyFn = dyn Fn(&[AsyncQuestionAnswer]) -> String + Send + Sync;

type NormalizeModelSlugFn = dyn Fn(&str) -> String + Send + Sync;

/// In-memory `AgentClient` that keeps its event channel open until `close()` or drop
/// and lets tests push arbitrary [`ClientEvent`]s on demand.
pub struct MockEventClient {
    events_tx: Mutex<Option<mpsc::UnboundedSender<ClientEvent>>>,
}

impl MockEventClient {
    pub fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let client = Arc::new(Self {
            events_tx: Mutex::new(Some(tx)),
        });
        (client, rx)
    }

    /// Sends an event to the client's receiver while the client remains open.
    pub fn send_event(&self, event: ClientEvent) -> bool {
        self.events_tx
            .lock()
            .as_ref()
            .is_some_and(|tx| tx.send(event).is_ok())
    }
}

impl TestAgentClient for MockEventClient {
    fn close(&self) -> BoxFuture<'_, ()> {
        self.events_tx.lock().take();
        Box::pin(async {})
    }
}

const MOCK_AUTH_GUIDANCE: ProviderAuthGuidanceTemplate = ProviderAuthGuidanceTemplate {
    default_binary: None,
    login_subcommand: None,
    api_key_env_var: None,
    custom_hint_i18n_key: None,
};

const MOCK_DESCRIPTORS: [HarnessDescriptor; HarnessType::COUNT] = [
    mock_descriptor(HarnessType::Antigravity, "antigravity", "Antigravity", None),
    mock_descriptor(HarnessType::Claude, "claude", "Claude", None),
    mock_descriptor(HarnessType::Codex, "codex", "Codex", None),
    mock_descriptor(HarnessType::Dsh, "dsh", "DSH", None),
    mock_descriptor(HarnessType::Acp, "acp", "ACP", None),
];

const MOCK_BUILTIN_DESCRIPTORS: [HarnessDescriptor; HarnessType::COUNT] = [
    mock_descriptor(
        HarnessType::Antigravity,
        "antigravity",
        "Antigravity",
        Some(BuiltinProfileSpec {
            id: "antigravity",
            sort_order: 0,
            is_default: true,
        }),
    ),
    mock_descriptor(
        HarnessType::Claude,
        "claude",
        "Claude",
        Some(BuiltinProfileSpec {
            id: "claude",
            sort_order: 1,
            is_default: false,
        }),
    ),
    mock_descriptor(
        HarnessType::Codex,
        "codex",
        "Codex",
        Some(BuiltinProfileSpec {
            id: "codex",
            sort_order: 2,
            is_default: false,
        }),
    ),
    mock_descriptor(
        HarnessType::Dsh,
        "dsh",
        "DSH",
        Some(BuiltinProfileSpec {
            id: "dsh",
            sort_order: 3,
            is_default: false,
        }),
    ),
    mock_descriptor(HarnessType::Acp, "acp", "ACP", None),
];

const fn mock_descriptor(
    ty: HarnessType,
    id_prefix: &'static str,
    display_name: &'static str,
    builtin_default_profile: Option<BuiltinProfileSpec>,
) -> HarnessDescriptor {
    HarnessDescriptor {
        ty,
        id_prefix,
        display_name,
        profile_default_name: display_name,
        default_icon: id_prefix,
        default_accent_color: "#6366f1",
        default_command_hint: id_prefix,
        builtin_default_profile,
        ui: HarnessUiSpec::native(None, &[]),
        auth_guidance: MOCK_AUTH_GUIDANCE,
        quick_env_presets: &[],
        silent_probe_env: &[],
        instruction_shims: &[],
    }
}

/// Configurable mock [`Harness`] allowing tests to exercise orchestration without concrete backends.
pub struct MockHarness {
    ty: HarnessType,
    descriptor: &'static HarnessDescriptor,
    capabilities: HarnessCapabilities,
    templates: &'static [HarnessTemplate],
    default_options: Option<HarnessOptions>,
    custom_api_spec: CustomApiEnvSpec,
    custom_api_spec_fn: Option<Arc<CustomApiSpecFn>>,
    dot_dir: Option<&'static str>,
    extra_path_search_dirs: Vec<PathBuf>,
    shared_mcp_grant_scope: Option<String>,
    full_access_mode_choice: Option<ConfigSelectOption>,
    auto_allow_mcp_fn: Option<Arc<AutoAllowMcpFn>>,
    encode_async_question_reply_fn: Option<Arc<EncodeAsyncQuestionReplyFn>>,
    normalize_model_slug_fn: Option<Arc<NormalizeModelSlugFn>>,
    spawn_fn: Option<Arc<SpawnClientFn>>,
    discover_models_fn: Option<Arc<DiscoverModelsFn>>,
    verify_fn: Option<Arc<VerifyProviderFn>>,
    onboarding_candidates: Vec<OnboardingHarnessCandidate>,
    quota: Option<Arc<dyn HarnessQuota>>,
    archive: Option<Arc<dyn HarnessSessionArchive>>,
    workspace: Option<Arc<dyn HarnessWorkspaceIntegration>>,
    diagnostics: Option<Arc<dyn HarnessDiagnostics>>,
    spawn_calls: AtomicUsize,
    invalidate_calls: AtomicUsize,
    shutdown_calls: AtomicUsize,
    external_models_discovered_calls: AtomicUsize,
}

impl MockHarness {
    pub fn new(ty: HarnessType) -> Self {
        Self {
            ty,
            descriptor: &MOCK_DESCRIPTORS[ty.index()],
            capabilities: HarnessCapabilities::default(),
            templates: &[],
            default_options: None,
            custom_api_spec: CustomApiEnvSpec::default(),
            custom_api_spec_fn: None,
            dot_dir: None,
            extra_path_search_dirs: Vec::new(),
            shared_mcp_grant_scope: None,
            full_access_mode_choice: None,
            auto_allow_mcp_fn: None,
            encode_async_question_reply_fn: None,
            normalize_model_slug_fn: None,
            spawn_fn: None,
            discover_models_fn: None,
            verify_fn: None,
            onboarding_candidates: Vec::new(),
            quota: None,
            archive: None,
            workspace: None,
            diagnostics: None,
            spawn_calls: AtomicUsize::new(0),
            invalidate_calls: AtomicUsize::new(0),
            shutdown_calls: AtomicUsize::new(0),
            external_models_discovered_calls: AtomicUsize::new(0),
        }
    }

    /// Creates a registry populated with default `MockHarness` instances for every [`HarnessType`].
    pub fn minimal_registry() -> Arc<HarnessRegistry> {
        let harnesses: Vec<Arc<dyn Harness>> = HarnessType::ALL
            .iter()
            .copied()
            .map(|ty| Arc::new(Self::new(ty)) as Arc<dyn Harness>)
            .collect();

        Arc::new(HarnessRegistry::from_harnesses(harnesses))
    }

    /// Creates a registry with built-in default profiles for every native [`HarnessType`].
    pub fn registry_with_default_profiles() -> Arc<HarnessRegistry> {
        let harnesses: Vec<Arc<dyn Harness>> = HarnessType::ALL
            .iter()
            .copied()
            .map(|ty| {
                Arc::new(Self::new(ty).with_descriptor(&MOCK_BUILTIN_DESCRIPTORS[ty.index()]))
                    as Arc<dyn Harness>
            })
            .collect();

        Arc::new(HarnessRegistry::from_harnesses(harnesses))
    }

    pub fn with_descriptor(mut self, descriptor: &'static HarnessDescriptor) -> Self {
        self.descriptor = descriptor;
        self
    }

    pub fn with_capabilities(mut self, capabilities: HarnessCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_templates(mut self, templates: &'static [HarnessTemplate]) -> Self {
        self.templates = templates;
        self
    }

    pub fn with_default_options(mut self, options: HarnessOptions) -> Self {
        self.default_options = Some(options);
        self
    }

    pub fn with_custom_api_spec(mut self, spec: CustomApiEnvSpec) -> Self {
        self.custom_api_spec = spec;
        self
    }

    pub fn with_custom_api_spec_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(&HarnessOptions) -> CustomApiEnvSpec + Send + Sync + 'static,
    {
        self.custom_api_spec_fn = Some(Arc::new(f));
        self
    }

    pub fn with_dot_dir(mut self, dot_dir: &'static str) -> Self {
        self.dot_dir = Some(dot_dir);
        self
    }

    pub fn with_extra_path_search_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.extra_path_search_dirs = dirs;
        self
    }

    pub fn with_shared_mcp_grant_scope(mut self, scope: impl Into<String>) -> Self {
        self.shared_mcp_grant_scope = Some(scope.into());
        self
    }

    pub fn with_spawn_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(
                ClientSpawnRequest,
            ) -> BoxFuture<
                'static,
                Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>,
            > + Send
            + Sync
            + 'static,
    {
        self.spawn_fn = Some(Arc::new(f));
        self
    }

    pub fn with_discover_models_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(
                ClientSpawnRequest,
            ) -> BoxFuture<'static, Result<Vec<DiscoveredProviderModel>, ChatError>>
            + Send
            + Sync
            + 'static,
    {
        self.discover_models_fn = Some(Arc::new(f));
        self
    }

    pub fn with_full_access_mode_choice(mut self, choice: ConfigSelectOption) -> Self {
        self.full_access_mode_choice = Some(choice);
        self
    }

    pub fn with_encode_async_question_reply<F>(mut self, f: F) -> Self
    where
        F: Fn(&[AsyncQuestionAnswer]) -> String + Send + Sync + 'static,
    {
        self.encode_async_question_reply_fn = Some(Arc::new(f));
        self
    }

    pub fn with_normalize_current_model_slug<F>(mut self, f: F) -> Self
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        self.normalize_model_slug_fn = Some(Arc::new(f));
        self
    }

    pub fn with_auto_allow_mcp_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(&HarnessOptions) -> bool + Send + Sync + 'static,
    {
        self.auto_allow_mcp_fn = Some(Arc::new(f));
        self
    }

    pub fn with_verify_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(&ProviderConfig, &BTreeMap<String, String>, bool) -> ProviderStatusSnapshot
            + Send
            + Sync
            + 'static,
    {
        self.verify_fn = Some(Arc::new(f));
        self
    }

    pub fn with_onboarding_candidates(
        mut self,
        candidates: Vec<OnboardingHarnessCandidate>,
    ) -> Self {
        self.onboarding_candidates = candidates;
        self
    }

    pub fn with_quota(mut self, quota: Arc<dyn HarnessQuota>) -> Self {
        self.quota = Some(quota);
        self
    }

    pub fn with_archive(mut self, archive: Arc<dyn HarnessSessionArchive>) -> Self {
        self.archive = Some(archive);
        self
    }

    pub fn with_workspace(mut self, workspace: Arc<dyn HarnessWorkspaceIntegration>) -> Self {
        self.workspace = Some(workspace);
        self
    }

    pub fn with_diagnostics(mut self, diagnostics: Arc<dyn HarnessDiagnostics>) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    pub fn spawn_calls(&self) -> usize {
        self.spawn_calls.load(Ordering::SeqCst)
    }

    pub fn invalidate_calls(&self) -> usize {
        self.invalidate_calls.load(Ordering::SeqCst)
    }

    pub fn shutdown_calls(&self) -> usize {
        self.shutdown_calls.load(Ordering::SeqCst)
    }

    pub fn external_models_discovered_calls(&self) -> usize {
        self.external_models_discovered_calls.load(Ordering::SeqCst)
    }
}

impl Harness for MockHarness {
    fn ty(&self) -> HarnessType {
        self.ty
    }

    fn descriptor(&self) -> &'static HarnessDescriptor {
        self.descriptor
    }

    fn capabilities(&self) -> HarnessCapabilities {
        self.capabilities
    }

    fn templates(&self) -> &'static [HarnessTemplate] {
        self.templates
    }

    fn default_options(&self, preset: Option<&str>) -> HarnessOptions {
        let mut options = self
            .default_options
            .clone()
            .unwrap_or_else(|| HarnessOptions::default_for(self.ty));

        if let Some(preset_id) = preset {
            options.preset = Some(preset_id.to_string());
        }

        options
    }

    fn config_ops(&self) -> &dyn HarnessConfigOps {
        self
    }

    fn runtime(&self) -> &dyn HarnessRuntime {
        self
    }

    fn probe(&self) -> &dyn HarnessProbe {
        self
    }

    fn quota(&self) -> Option<&dyn HarnessQuota> {
        self.quota.as_deref()
    }

    fn archive(&self) -> Option<&dyn HarnessSessionArchive> {
        self.archive.as_deref()
    }

    fn workspace(&self) -> Option<&dyn HarnessWorkspaceIntegration> {
        self.workspace.as_deref()
    }

    fn diagnostics(&self) -> Option<&dyn HarnessDiagnostics> {
        self.diagnostics.as_deref()
    }
}

impl HarnessConfigOps for MockHarness {
    fn effective_preset_meta(&self, _options: &HarnessOptions) -> EffectiveHarnessMeta {
        self.descriptor.default_effective_meta()
    }

    fn build_launch_spec(&self, options: &HarnessOptions) -> ProviderLaunchSpec {
        let command = if options.command.trim().is_empty() {
            self.descriptor.default_command_hint.to_string()
        } else {
            options.command.trim().to_string()
        };

        ProviderLaunchSpec {
            command,
            args: options.args.clone(),
        }
    }

    fn resolve_session_policy(&self, _options: &HarnessOptions) -> ClientSessionPolicy {
        self.capabilities.default_session_policy
    }

    fn auto_allow_mcp_in_auto_mode(&self, options: &HarnessOptions) -> bool {
        self.auto_allow_mcp_fn.as_ref().is_some_and(|f| f(options))
    }

    fn apply_dir_env(&self, env: &mut BTreeMap<String, String>, options: &HarnessOptions) {
        apply_dir_field_env(self.descriptor.ui.dir_field, env, options);
    }

    fn default_dot_dir(&self) -> Option<&'static str> {
        self.dot_dir
    }

    fn resolve_home_dir_in_env(
        &self,
        env_map: &BTreeMap<String, String>,
        fallback_home: Option<&Path>,
    ) -> Option<PathBuf> {
        resolve_dot_dir_in_env(
            self.descriptor.ui.dir_field,
            self.dot_dir,
            env_map,
            fallback_home,
        )
    }

    fn custom_api_spec(&self, options: &HarnessOptions) -> CustomApiEnvSpec {
        if let Some(spec_fn) = self.custom_api_spec_fn.as_ref() {
            return spec_fn(options);
        }

        self.custom_api_spec
    }

    fn extra_path_search_dirs(&self, _home: &Path, _platform: &str) -> Vec<PathBuf> {
        self.extra_path_search_dirs.clone()
    }

    fn is_runtime_config_equal(&self, a: &ProviderConfig, b: &ProviderConfig) -> bool {
        default_is_runtime_config_equal(self.descriptor, a, b)
    }

    fn default_mode_option(&self) -> ChatConfigOption {
        ChatConfigOption::select(
            "mode",
            "Mode",
            "default",
            vec![ConfigSelectOption::new("default", "Default")],
        )
    }

    fn full_access_mode_choice(&self) -> ConfigSelectOption {
        self.full_access_mode_choice.clone().unwrap_or_else(|| {
            ConfigSelectOption::new("full-access", "Full access")
                .with_description("Auto-approve all tool permission requests without asking.")
                .with_elevated_permission(true)
        })
    }

    fn encode_async_question_reply(&self, replies: &[AsyncQuestionAnswer]) -> String {
        if let Some(f) = self.encode_async_question_reply_fn.as_ref() {
            return f(replies);
        }

        format_plain_async_question_replies(replies)
    }

    fn normalize_current_model_slug(&self, slug: &str) -> String {
        if let Some(f) = self.normalize_model_slug_fn.as_ref() {
            return f(slug);
        }

        slug.to_string()
    }
}

impl HarnessRuntime for MockHarness {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        self.spawn_calls.fetch_add(1, Ordering::SeqCst);

        if let Some(spawn_fn) = self.spawn_fn.as_ref() {
            let fut = spawn_fn(request);
            return Box::pin(fut);
        }

        Box::pin(async move {
            let (client, rx) = MockEventClient::new();
            let shared: SharedAgentClient = client;
            Ok((shared, rx))
        })
    }

    fn discover_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>> {
        if let Some(discover_fn) = self.discover_models_fn.as_ref() {
            let fut = discover_fn(request);
            return Box::pin(fut);
        }

        Box::pin(async { Ok(Vec::new()) })
    }

    fn on_external_models_discovered<'a>(
        &'a self,
        _provider_id: &'a ProviderId,
    ) -> BoxFuture<'a, ()> {
        self.external_models_discovered_calls
            .fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }

    fn shared_mcp_grant_scope(&self, _provider_id: &ProviderId) -> Option<String> {
        self.shared_mcp_grant_scope.clone()
    }

    fn invalidate_pool<'a>(&'a self, _provider_id: Option<&'a ProviderId>) -> BoxFuture<'a, ()> {
        self.invalidate_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

impl HarnessProbe for MockHarness {
    fn verify_provider<'a>(
        &'a self,
        provider: &'a ProviderConfig,
        base_env: &'a BTreeMap<String, String>,
        ignore_disabled: bool,
    ) -> BoxFuture<'a, ProviderStatusSnapshot> {
        let snapshot = if let Some(verify_fn) = self.verify_fn.as_ref() {
            verify_fn(provider, base_env, ignore_disabled)
        } else {
            let active = provider.enabled || ignore_disabled;

            ProviderStatusSnapshot {
                provider_id: provider.id.clone(),
                status: if active {
                    ProviderStatus::Ready
                } else {
                    ProviderStatus::Disabled
                },
                installed: active,
                resolved_path: active.then(|| format!("/mock/{}", self.descriptor.id_prefix)),
                version: active.then(|| "1.0.0".to_string()),
                checked_at_ms: now_ms(),
                error: None,
                discovered_models: None,
            }
        };

        Box::pin(async move { snapshot })
    }

    fn detect_onboarding_candidates<'a>(
        &'a self,
        _existing: &'a [ProviderConfig],
        _base_env: &'a BTreeMap<String, String>,
        _provider_envs: &'a BTreeMap<ProviderId, BTreeMap<String, String>>,
    ) -> BoxFuture<'a, Vec<OnboardingHarnessCandidate>> {
        let candidates = self.onboarding_candidates.clone();
        Box::pin(async move { candidates })
    }
}
