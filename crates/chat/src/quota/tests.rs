use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use nmd_agent_core::agent_client::{BoxFuture, ProviderTelemetrySink};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    CustomApiEnvSpec, HarnessQuota, HarnessRegistry, MockHarness, NormalizedQuotaUpdate,
    QuotaProbeContext, QuotaProbeEnv, QuotaProbeOutcome,
};
use nmd_agent_core::host_events::{HostEvent, HostEventBus};
use nmd_base::FieldPatch;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::{ProviderApiProtocol, ProviderType};
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus, QuotaWindow, QuotaWindowType,
};
use nmd_storage::provider::{HarnessOptions, ProviderApiConfig, ProviderConfig};
use parking_lot::Mutex;
use tokio::time::timeout;

use super::service::{
    ProviderQuotaService, QuotaProbeBackend, QuotaServiceConfig,
    is_subscription_quota_provider_in_registry,
};

struct NoopQuota;

impl HarnessQuota for NoopQuota {
    fn probe<'a>(
        &'a self,
        ctx: QuotaProbeContext<'a>,
    ) -> BoxFuture<'a, Result<QuotaProbeOutcome, ChatError>> {
        let provider_id = ctx.provider.id.clone();
        let ty = ctx.provider.ty();
        let checked_at_ms = ctx.checked_at_ms;

        Box::pin(async move {
            Ok(QuotaProbeOutcome {
                snapshot: ProviderQuotaSnapshot {
                    provider_id,
                    provider_type: ty,
                    status: ProviderQuotaStatus::Ok,
                    source: Some(ProviderQuotaSource::Sdk),
                    plan_type: None,
                    email: None,
                    windows: Vec::new(),
                    extra_usage: None,
                    checked_at_ms,
                    updated_at_ms: Some(checked_at_ms),
                    unavailable_reason: None,
                    error: None,
                    retry_at_ms: None,
                },
            })
        })
    }
}

fn quota_test_harnesses() -> Arc<HarnessRegistry> {
    let claude = Arc::new(
        MockHarness::new(ProviderType::Claude)
            .with_quota(Arc::new(NoopQuota))
            .with_custom_api_spec(CustomApiEnvSpec {
                endpoint_env: Some("ANTHROPIC_BASE_URL"),
                api_key_env: Some("ANTHROPIC_API_KEY"),
                default_protocol: ProviderApiProtocol::Anthropic,
                ..CustomApiEnvSpec::default()
            }),
    );

    let codex = Arc::new(
        MockHarness::new(ProviderType::Codex)
            .with_quota(Arc::new(NoopQuota))
            .with_custom_api_spec(CustomApiEnvSpec {
                endpoint_env: Some("OPENAI_BASE_URL"),
                api_key_env: Some("OPENAI_API_KEY"),
                default_protocol: ProviderApiProtocol::OpenAi,
                ..CustomApiEnvSpec::default()
            }),
    );

    Arc::new(HarnessRegistry::from_harnesses(vec![claude, codex]))
}

fn make_provider(id: &str, ty: ProviderType) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: id.to_string(),
        icon: id.to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: HarnessOptions::default_for(ty),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    }
}

struct StubQuotaBackend {
    harnesses: Arc<HarnessRegistry>,
    providers: Mutex<Vec<ProviderConfig>>,
    probe_calls: AtomicUsize,
    fail_claude: AtomicBool,
}

impl QuotaProbeBackend for StubQuotaBackend {
    fn harnesses(&self) -> &Arc<HarnessRegistry> {
        &self.harnesses
    }

    fn list_providers(&self) -> BoxFuture<'_, Result<Vec<ProviderConfig>, ChatError>> {
        let list = self.providers.lock().clone();
        Box::pin(async move { Ok(list) })
    }

    fn resolve_probe_env(
        &self,
        _provider: ProviderConfig,
    ) -> BoxFuture<'_, Result<QuotaProbeEnv, ChatError>> {
        Box::pin(async move {
            Ok(QuotaProbeEnv {
                env: BTreeMap::new(),
                env_overrides: BTreeMap::new(),
                unset_env: Vec::new(),
                cwd: PathBuf::from("."),
                debug_log_path: None,
            })
        })
    }

    fn probe_provider(
        &self,
        provider: ProviderConfig,
        checked_at_ms: u64,
        _timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<QuotaProbeOutcome, ChatError>> {
        self.probe_calls.fetch_add(1, Ordering::SeqCst);
        let should_fail =
            provider.ty() == ProviderType::Claude && self.fail_claude.load(Ordering::SeqCst);

        Box::pin(async move {
            if should_fail {
                return Err(ChatError::internal("network timeout"));
            }

            let ty = provider.ty();

            Ok(QuotaProbeOutcome {
                snapshot: ProviderQuotaSnapshot {
                    provider_id: provider.id,
                    provider_type: ty,
                    status: ProviderQuotaStatus::Ok,
                    source: Some(ProviderQuotaSource::Sdk),
                    plan_type: Some("max".to_string()),
                    email: Some("dev@example.com".to_string()),
                    windows: vec![QuotaWindow {
                        id: "five_hour".to_string(),
                        window_type: QuotaWindowType::Session,
                        label: "Session".to_string(),
                        label_i18n_key: None,
                        group: None,
                        group_description: None,
                        used_percent: 20.0,
                        resets_at_ms: Some(checked_at_ms + 60_000),
                        window_duration_mins: Some(300),
                    }],
                    extra_usage: None,
                    checked_at_ms,
                    updated_at_ms: Some(checked_at_ms),
                    unavailable_reason: None,
                    error: None,
                    retry_at_ms: None,
                },
            })
        })
    }
}

#[tokio::test]
async fn quota_service_handles_ttl_force_error_retention_and_live_updates() {
    let harnesses = quota_test_harnesses();
    let claude = make_provider("claude", ProviderType::Claude);
    let claude_id = claude.id.clone();

    let backend = Arc::new(StubQuotaBackend {
        harnesses,
        providers: Mutex::new(vec![claude]),
        probe_calls: AtomicUsize::new(0),
        fail_claude: AtomicBool::new(false),
    });

    let bus = HostEventBus::new();
    let mut host_rx = bus.subscribe();

    let service = ProviderQuotaService::spawn_with_backend(
        Arc::clone(&backend) as Arc<dyn QuotaProbeBackend>,
        bus,
        QuotaServiceConfig {
            auto_refresh_ttl_ms: 60_000,
            live_coalesce_ms: 0,
            probe_timeout: Duration::from_secs(5),
        },
    );

    // Initial refresh probes once.
    let first = service
        .refresh_quota(Some(claude_id.clone()), false)
        .await
        .expect("refresh");
    assert_eq!(backend.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].status, ProviderQuotaStatus::Ok);
    assert_eq!(first[0].windows[0].used_percent, 20.0);

    // Non-forced refresh within TTL hits cache without probing.
    let cached = service
        .refresh_quota(Some(claude_id.clone()), false)
        .await
        .expect("cached");
    assert_eq!(backend.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(cached[0].windows[0].used_percent, 20.0);

    // Forced refresh failing retains previous windows and marks status Error with retry_at_ms.
    backend.fail_claude.store(true, Ordering::SeqCst);
    let errored = service
        .refresh_quota(Some(claude_id.clone()), true)
        .await
        .expect("errored");
    assert_eq!(backend.probe_calls.load(Ordering::SeqCst), 2);
    assert_eq!(errored[0].status, ProviderQuotaStatus::Error);
    assert_eq!(errored[0].windows.len(), 1);
    assert!(errored[0].retry_at_ms.is_some());

    // Live quota update immediately recovers snapshot to Ok with updated percent.
    service.record_live_quota(
        claude_id.clone(),
        NormalizedQuotaUpdate {
            harness_type: ProviderType::Claude,
            windows: vec![QuotaWindow {
                id: "five_hour".to_string(),
                window_type: QuotaWindowType::Session,
                label: "Session".to_string(),
                label_i18n_key: Some("quota.window_session".to_string()),
                group: None,
                group_description: None,
                used_percent: 55.0,
                resets_at_ms: None,
                window_duration_mins: Some(300),
            }],
            extra_usage: FieldPatch::Unchanged,
            plan_type: None,
            email: None,
            require_display_data: false,
        },
    );

    timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(HostEvent::ProviderQuotas(quotas)) = host_rx.recv().await
                && quotas
                    .first()
                    .is_some_and(|q| q.source == Some(ProviderQuotaSource::Live))
            {
                assert_eq!(quotas[0].status, ProviderQuotaStatus::Ok);
                assert_eq!(quotas[0].windows[0].used_percent, 55.0);
                break;
            }
        }
    })
    .await
    .expect("live host event");

    service.shutdown();
}

#[tokio::test]
async fn quota_service_excludes_custom_endpoint_providers_and_reconciles_transitions() {
    let harnesses = quota_test_harnesses();
    let mut claude = make_provider("claude", ProviderType::Claude);
    let mut codex = make_provider("codex", ProviderType::Codex);

    codex
        .options
        .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
            "https://custom-codex.example/v1",
            "sk-test",
        )));

    assert!(is_subscription_quota_provider_in_registry(
        &harnesses, &claude
    ));
    assert!(!is_subscription_quota_provider_in_registry(
        &harnesses, &codex
    ));
    let claude_id = claude.id.clone();
    let codex_id = codex.id.clone();

    let backend = Arc::new(StubQuotaBackend {
        harnesses,
        providers: Mutex::new(vec![claude.clone(), codex.clone()]),
        probe_calls: AtomicUsize::new(0),
        fail_claude: AtomicBool::new(false),
    });

    let bus = HostEventBus::new();
    let mut host_rx = bus.subscribe();

    let service = ProviderQuotaService::spawn_with_backend(
        Arc::clone(&backend) as Arc<dyn QuotaProbeBackend>,
        bus,
        QuotaServiceConfig {
            auto_refresh_ttl_ms: 60_000,
            live_coalesce_ms: 0,
            probe_timeout: Duration::from_secs(5),
        },
    );

    // Refreshing all only probes and returns Claude; custom-endpoint Codex is excluded.
    let all = service
        .refresh_quota(None, true)
        .await
        .expect("refresh all");
    assert_eq!(backend.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].provider_id, claude_id);
    assert_eq!(all[0].status, ProviderQuotaStatus::Ok);

    // Refreshing the custom-endpoint provider directly does not probe it or return it.
    let targeted = service
        .refresh_quota(Some(codex_id.clone()), true)
        .await
        .expect("targeted refresh");
    assert_eq!(backend.probe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(targeted.len(), 1);
    assert_eq!(targeted[0].provider_id, claude_id);

    // Live quota updates for a custom-endpoint provider are ignored.
    service.record_live_quota(
        codex_id.clone(),
        NormalizedQuotaUpdate {
            harness_type: ProviderType::Codex,
            windows: vec![QuotaWindow {
                id: "primary".to_string(),
                window_type: QuotaWindowType::Session,
                label: "Session".to_string(),
                label_i18n_key: None,
                group: None,
                group_description: None,
                used_percent: 88.0,
                resets_at_ms: None,
                window_duration_mins: Some(300),
            }],
            extra_usage: FieldPatch::Unchanged,
            plan_type: None,
            email: None,
            require_display_data: true,
        },
    );

    // Adding a custom endpoint to Claude drops its cached quota immediately on sync_providers.
    claude
        .options
        .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
            "https://custom-claude.example",
            "",
        )));

    let updated_both_custom = vec![claude.clone(), codex.clone()];
    *backend.providers.lock() = updated_both_custom.clone();
    service.sync_providers(updated_both_custom);

    timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(HostEvent::ProviderQuotas(quotas)) = host_rx.recv().await
                && quotas.is_empty()
            {
                break;
            }
        }
    })
    .await
    .expect("empty quotas after Claude gained custom endpoint");

    assert!(service.get_quotas().is_empty());

    // Clearing Codex's custom endpoint brings it back into subscription quota tracking.
    codex.options.set_custom_api(None);
    let codex_restored = vec![claude, codex];
    *backend.providers.lock() = codex_restored.clone();
    service.sync_providers(codex_restored);
    let after_restore = service
        .refresh_quota(None, true)
        .await
        .expect("refresh after restore");

    assert_eq!(backend.probe_calls.load(Ordering::SeqCst), 2);
    assert_eq!(after_restore.len(), 1);
    assert_eq!(after_restore[0].provider_id, codex_id);
    assert_eq!(after_restore[0].status, ProviderQuotaStatus::Ok);
    service.shutdown();
}

#[tokio::test]
async fn record_live_quota_updates_snapshot_via_normalized_telemetry_sink() {
    let harnesses = quota_test_harnesses();
    let claude = make_provider("claude", ProviderType::Claude);
    let claude_id = claude.id.clone();

    let backend = Arc::new(StubQuotaBackend {
        harnesses,
        providers: Mutex::new(vec![claude]),
        probe_calls: AtomicUsize::new(0),
        fail_claude: AtomicBool::new(false),
    });

    let bus = HostEventBus::new();
    let mut host_rx = bus.subscribe();

    let service = ProviderQuotaService::spawn_with_backend(
        Arc::clone(&backend) as Arc<dyn QuotaProbeBackend>,
        bus,
        QuotaServiceConfig {
            auto_refresh_ttl_ms: 60_000,
            live_coalesce_ms: 0,
            probe_timeout: Duration::from_secs(5),
        },
    );

    let sink: Arc<dyn ProviderTelemetrySink> = Arc::new(service.clone());

    sink.record_live_quota(
        claude_id.clone(),
        NormalizedQuotaUpdate {
            harness_type: ProviderType::Claude,
            windows: vec![QuotaWindow {
                id: "five_hour".to_string(),
                window_type: QuotaWindowType::Session,
                label: "5h".to_string(),
                label_i18n_key: Some("quota.window.five_hour".to_string()),
                group: None,
                group_description: None,
                used_percent: 42.0,
                resets_at_ms: Some(1_800_000_000_000),
                window_duration_mins: Some(300),
            }],
            extra_usage: FieldPatch::Unchanged,
            plan_type: Some("max".to_string()),
            email: Some("dev@example.com".to_string()),
            require_display_data: false,
        },
    );

    timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(HostEvent::ProviderQuotas(quotas)) = host_rx.recv().await
                && quotas
                    .iter()
                    .any(|q| q.provider_id == claude_id && q.status == ProviderQuotaStatus::Ok)
            {
                break;
            }
        }
    })
    .await
    .expect("live quota published");

    let snaps = service.get_quotas();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].provider_id, claude_id);
    assert_eq!(snaps[0].source, Some(ProviderQuotaSource::Live));
    assert_eq!(snaps[0].plan_type.as_deref(), Some("max"));
    assert_eq!(snaps[0].email.as_deref(), Some("dev@example.com"));
    assert_eq!(snaps[0].windows.len(), 1);
    assert_eq!(snaps[0].windows[0].used_percent, 42.0);
    assert_eq!(
        snaps[0].windows[0].label_i18n_key.as_deref(),
        Some("quota.window.five_hour")
    );

    service.shutdown();
}
