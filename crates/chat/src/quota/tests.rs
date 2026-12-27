use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use nmd_agent_core::agent_client::{BoxFuture, LiveRateLimitEvent};
use nmd_agent_core::drivers::default_builtin_providers;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::host_events::{HostEvent, HostEventBus};
use nmd_base::id::ProviderId;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaExtraUsage, QuotaWindow, QuotaWindowType,
};
use nmd_storage::provider::{ProviderApiConfig, ProviderConfig};
use parking_lot::Mutex;
use serde_json::json;
use tokio::time::timeout;

use super::antigravity::{
    ANTIGRAVITY_DISABLE_AUTO_UPDATE_ENV_KEY, apply_antigravity_usage_env,
    normalize_antigravity_usage_response, parse_antigravity_usage_json,
};
use super::claude::{
    ClaudeScopedLimitNames, normalize_claude_rate_limit_event, normalize_claude_usage_response,
};
use super::codex::{normalize_codex_rate_limit_update, normalize_codex_rate_limits};
use super::service::{
    ProviderQuotaService, QuotaProbeBackend, QuotaProbeOutcome, QuotaServiceConfig,
    ResolvedQuotaProbeEnv, is_subscription_quota_provider,
};

#[test]
fn claude_normalization_handles_windows_model_scoped_extra_usage_and_live_events() {
    let account = json!({
        "email": "alice@example.com",
        "subscriptionType": "max",
        "apiProvider": "firstParty"
    });

    let response = json!({
        "subscription_type": "max",
        "rate_limits_available": true,
        "rate_limits": {
            "five_hour": {
                "utilization": 24.5,
                "resets_at": "2026-06-01T15:00:00.000Z"
            },
            "seven_day": {
                "utilization": 61.2,
                "resets_at": "2026-06-05T00:00:00.000Z"
            },
            "model_scoped": [
                {
                    "display_name": "Fable",
                    "utilization": 12.0,
                    "resets_at": "2026-06-05T00:00:00.000Z"
                }
            ],
            "extra_usage": {
                "is_enabled": true,
                "monthly_limit": 5000,
                "used_credits": 1250,
                "utilization": 25.0,
                "currency": "usd"
            }
        }
    });

    let (snap, scoped) = normalize_claude_usage_response(
        ProviderId::from("claude-code"),
        Some(&response),
        Some(&account),
        1_750_000_000_000,
        ProviderQuotaSource::Sdk,
    );

    assert_eq!(snap.status, ProviderQuotaStatus::Ok);
    assert_eq!(snap.plan_type.as_deref(), Some("max"));
    assert_eq!(snap.email.as_deref(), Some("alice@example.com"));
    assert_eq!(
        snap.windows
            .iter()
            .map(|w| w.id.as_str())
            .collect::<Vec<_>>(),
        vec!["five_hour", "seven_day", "seven_day_fable"]
    );
    assert_eq!(snap.windows[0].used_percent, 24.5);
    assert_eq!(scoped.overage_included.as_deref(), Some("Fable"));
    assert_eq!(
        snap.extra_usage,
        Some(QuotaExtraUsage::Currency {
            enabled: true,
            currency_code: "USD".to_string(),
            spent: Some(12.5),
            limit: Some(50.0),
            spent_percent: Some(25.0),
            balance: None,
            disabled_reason: None,
        })
    );

    // Live rate_limit_event scales 0..1 -> 0..100 and epoch seconds -> ms.
    let live_standard = normalize_claude_rate_limit_event(
        &json!({
            "rateLimitType": "five_hour",
            "utilization": 0.425,
            "resetsAt": 1_750_005_000
        }),
        &scoped,
    );
    assert_eq!(live_standard.len(), 1);
    assert_eq!(live_standard[0].used_percent, 42.5);
    assert_eq!(live_standard[0].resets_at_ms, Some(1_750_005_000_000));

    let live_scoped = normalize_claude_rate_limit_event(
        &json!({
            "rateLimitType": "seven_day_overage_included",
            "utilization": 0.3,
            "resetsAt": 1_750_100_000
        }),
        &scoped,
    );
    assert_eq!(live_scoped.len(), 1);
    assert_eq!(live_scoped[0].id, "seven_day_fable");
    assert_eq!(live_scoped[0].used_percent, 30.0);

    // Logged-out account reporting tokenSource: "none" is classified as NotSignedIn.
    let (logged_out, _) = normalize_claude_usage_response(
        ProviderId::from("claude-code"),
        None,
        Some(&json!({ "apiProvider": "firstParty", "tokenSource": "none" })),
        1_000,
        ProviderQuotaSource::Sdk,
    );
    assert_eq!(logged_out.status, ProviderQuotaStatus::Unavailable);
    assert_eq!(
        logged_out.unavailable_reason,
        Some(ProviderQuotaUnavailableReason::NotSignedIn)
    );

    let (api_key, _) = normalize_claude_usage_response(
        ProviderId::from("claude-code"),
        Some(&json!({ "rate_limits_available": false, "rate_limits": null })),
        Some(&json!({ "apiKeySource": "env", "apiProvider": "firstParty" })),
        1_000,
        ProviderQuotaSource::Sdk,
    );

    assert_eq!(
        api_key.unavailable_reason,
        Some(ProviderQuotaUnavailableReason::ApiKey)
    );
}

#[test]
fn codex_normalization_filters_model_limits_and_classifies_accounts() {
    let account = json!({
        "account": {
            "type": "chatgpt",
            "email": "bob@example.com",
            "planType": "pro"
        },
        "requiresOpenaiAuth": false
    });

    let response = json!({
        "rateLimitsByLimitId": {
            "codex": {
                "limitId": "codex",
                "planType": "pro",
                "primary": { "usedPercent": 35.0, "windowDurationMins": 300, "resetsAt": 1_750_005_000 },
                "secondary": { "usedPercent": 80.0, "windowDurationMins": 10080, "resetsAt": 1_750_500_000 },
                "credits": { "hasCredits": true, "unlimited": false, "balance": "1,250.5" }
            }
        }
    });

    let snap = normalize_codex_rate_limits(
        ProviderId::from("codex"),
        Some(&response),
        Some(&account),
        1_750_000_000_000,
        ProviderQuotaSource::Rpc,
    );

    assert_eq!(snap.status, ProviderQuotaStatus::Ok);
    assert_eq!(snap.plan_type.as_deref(), Some("pro"));
    assert_eq!(snap.email.as_deref(), Some("bob@example.com"));
    assert_eq!(snap.windows.len(), 2);
    assert_eq!(snap.windows[0].window_type, QuotaWindowType::Session);
    assert_eq!(snap.windows[1].window_type, QuotaWindowType::Weekly);
    assert_eq!(
        snap.extra_usage,
        Some(QuotaExtraUsage::Credits {
            enabled: true,
            balance: Some(1250.5),
            unlimited: false,
        })
    );

    let ignored = normalize_codex_rate_limit_update(&json!({
        "limitId": "o3-mini",
        "primary": { "usedPercent": 99.0 }
    }));
    assert!(ignored.ignored);

    let api_key = normalize_codex_rate_limits(
        ProviderId::from("codex"),
        None,
        Some(&json!({ "account": { "type": "apiKey" } })),
        1_000,
        ProviderQuotaSource::Rpc,
    );

    assert_eq!(
        api_key.unavailable_reason,
        Some(ProviderQuotaUnavailableReason::ApiKey)
    );
}

#[test]
fn antigravity_normalization_parses_prefixed_json_groups_and_disables_updater() {
    let stdout = "Initializing CLI...\n{\"status\":\"SUCCESS\",\"command\":{\"data\":{\"groups\":[{\"name\":\"Gemini Pro\",\"description\":\"Pro models\",\"buckets\":[{\"id\":\"gem-5h\",\"window\":\"5h\",\"remaining_fraction\":0.75,\"reset_time\":\"2026-06-01T15:00:00Z\"},{\"id\":\"gem-7d\",\"window\":\"weekly\",\"remaining_fraction\":0.4,\"reset_time\":\"1970-01-01T00:00:00Z\"}]}]}}}";
    let payload = parse_antigravity_usage_json(stdout).expect("json payload");

    let snap = normalize_antigravity_usage_response(
        ProviderId::from("antigravity"),
        Some(&payload),
        "",
        1_750_000_000_000,
        ProviderQuotaSource::Cli,
    )
    .expect("snapshot");

    assert_eq!(snap.status, ProviderQuotaStatus::Ok);
    assert_eq!(snap.windows.len(), 2);
    assert_eq!(snap.windows[0].group.as_deref(), Some("Gemini Pro"));
    assert_eq!(snap.windows[0].used_percent, 25.0);
    assert!(snap.windows[0].resets_at_ms.is_some());
    assert_eq!(snap.windows[1].used_percent, 60.0);
    // Epoch-0 reset timestamp must be omitted.
    assert_eq!(snap.windows[1].resets_at_ms, None);

    let mut env = BTreeMap::new();
    env.insert(
        "agy_cli_disable_auto_update".to_string(),
        "false".to_string(),
    );
    apply_antigravity_usage_env(&mut env);

    assert_eq!(
        env.get(ANTIGRAVITY_DISABLE_AUTO_UPDATE_ENV_KEY)
            .map(String::as_str),
        Some("true")
    );
}

struct StubQuotaBackend {
    providers: Mutex<Vec<ProviderConfig>>,
    probe_calls: AtomicUsize,
    fail_claude: AtomicBool,
}

impl QuotaProbeBackend for StubQuotaBackend {
    fn list_providers(&self) -> BoxFuture<'_, Result<Vec<ProviderConfig>, ChatError>> {
        let list = self.providers.lock().clone();
        Box::pin(async move { Ok(list) })
    }

    fn resolve_probe_env(
        &self,
        _provider: ProviderConfig,
    ) -> BoxFuture<'_, Result<ResolvedQuotaProbeEnv, ChatError>> {
        Box::pin(async move {
            Ok(ResolvedQuotaProbeEnv {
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
                claude_scoped_names: Some(ClaudeScopedLimitNames {
                    overage_included: None,
                }),
            })
        })
    }
}

#[tokio::test]
async fn quota_service_handles_ttl_force_error_retention_and_live_updates() {
    let providers: Vec<ProviderConfig> = default_builtin_providers()
        .into_iter()
        .filter(|p| p.ty() == ProviderType::Claude)
        .collect();
    let claude_id = providers[0].id.clone();

    let backend = Arc::new(StubQuotaBackend {
        providers: Mutex::new(providers),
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

    // Live rate-limit update immediately recovers snapshot to Ok with updated percent.
    service.ingest_live_rate_limit(
        claude_id.clone(),
        LiveRateLimitEvent::Claude {
            rate_limit_info: json!({
                "rateLimitType": "five_hour",
                "utilization": 0.55
            }),
            account: None,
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
    let mut claude = default_builtin_providers()
        .into_iter()
        .find(|p| p.ty() == ProviderType::Claude)
        .expect("claude builtin");
    let mut codex = default_builtin_providers()
        .into_iter()
        .find(|p| p.ty() == ProviderType::Codex)
        .expect("codex builtin");

    codex
        .options
        .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
            "https://custom-codex.example/v1",
            "sk-test",
        )));

    assert!(is_subscription_quota_provider(&claude));
    assert!(!is_subscription_quota_provider(&codex));
    let claude_id = claude.id.clone();
    let codex_id = codex.id.clone();

    let backend = Arc::new(StubQuotaBackend {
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

    // Live rate-limit updates for a custom-endpoint provider are ignored.
    service.ingest_live_rate_limit(
        codex_id.clone(),
        LiveRateLimitEvent::Codex {
            rate_limits: json!({
                "limitId": "codex",
                "primary": { "usedPercent": 88.0, "windowDurationMins": 300 }
            }),
            account: None,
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
    use nmd_agent_core::agent_client::ProviderTelemetrySink;
    use nmd_agent_core::harness::NormalizedQuotaUpdate;
    use nmd_base::FieldPatch;
    use nmd_protocol::quota::{QuotaWindow, QuotaWindowType};

    let claude = default_builtin_providers()
        .into_iter()
        .find(|p| p.ty() == ProviderType::Claude)
        .expect("claude builtin");
    let claude_id = claude.id.clone();

    let backend = Arc::new(StubQuotaBackend {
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
