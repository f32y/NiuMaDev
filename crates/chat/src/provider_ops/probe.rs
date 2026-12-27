use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use nmd_agent_core::harness::{HarnessRegistry, OnboardingHarnessCandidate};
use nmd_agent_core::provider_env::{
    EffectiveProviderEnv, apply_resolved_env, resolve_effective_provider_env_with_ops,
};
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::{ProviderStatus, ProviderStatusSnapshot};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::secret_cipher::{ResolvedEnvVar, ResolvedProviderSecrets};
use uuid::Uuid;

use crate::time::now_ms;

/// Constructs a new persisted `ProviderConfig` from a named harness template preset.
/// Returns `None` for presets without a default command (such as `"custom"`) or unknown preset IDs.
pub fn build_acp_preset_provider_config(
    harnesses: &HarnessRegistry,
    preset_id: &str,
    sort_order: u32,
) -> Option<ProviderConfig> {
    for harness in harnesses.all() {
        let Some(template) = harness
            .templates()
            .iter()
            .find(|tpl| tpl.preset_id == Some(preset_id) && !tpl.default_command.trim().is_empty())
        else {
            continue;
        };

        let short_uid = &Uuid::new_v4().to_string()[..8];

        return Some(ProviderConfig {
            id: ProviderId::from(format!("{preset_id}-{short_uid}")),
            name: template.label.to_string(),
            icon: template.icon.to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: harness.default_options(Some(preset_id)),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order,
        });
    }

    None
}

/// Verifies a provider configuration (saved or unsaved draft) by resolving its effective
/// environment and delegating to the registered harness probe.
pub async fn verify_provider_draft(
    harnesses: &HarnessRegistry,
    provider: &ProviderConfig,
    provider_secrets: &ResolvedProviderSecrets,
    global_env: &[ResolvedEnvVar],
    ignore_disabled: bool,
) -> ProviderStatusSnapshot {
    let base_env = LoginShellEnv::resolve_async().await;

    verify_provider_draft_with_base_env(
        harnesses,
        provider,
        provider_secrets,
        global_env,
        &base_env,
        ignore_disabled,
    )
    .await
}

pub(crate) async fn verify_provider_draft_with_base_env(
    harnesses: &HarnessRegistry,
    provider: &ProviderConfig,
    provider_secrets: &ResolvedProviderSecrets,
    global_env: &[ResolvedEnvVar],
    base_env: &BTreeMap<String, String>,
    ignore_disabled: bool,
) -> ProviderStatusSnapshot {
    let checked_at_ms = now_ms();

    if !provider.enabled && !ignore_disabled {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatus::Disabled,
            installed: false,
            resolved_path: None,
            version: None,
            checked_at_ms,
            error: None,
            discovered_models: None,
        };
    }

    let Some(harness) = harnesses.get(provider.ty()) else {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatus::Error,
            installed: false,
            resolved_path: None,
            version: None,
            checked_at_ms,
            error: Some(format!(
                "Unsupported harness type '{}'",
                provider.ty().as_str()
            )),
            discovered_models: None,
        };
    };

    let resolved_env = resolve_effective_provider_env_with_ops(
        provider,
        harness.config_ops(),
        provider_secrets,
        global_env,
    );

    let mut full_env = base_env.clone();
    apply_resolved_env(&mut full_env, &resolved_env);
    harness
        .config_ops()
        .apply_dir_env(&mut full_env, &provider.options);

    harness
        .probe()
        .verify_provider(provider, &full_env, ignore_disabled)
        .await
}

/// Concurrently detects all configured providers (ignoring `enabled = false`) plus any
/// unconfigured harness preset templates whose default CLI executable exists on `PATH`.
pub async fn detect_onboarding_harnesses(
    harnesses: Arc<HarnessRegistry>,
    providers: Vec<ProviderConfig>,
    secrets_by_provider: BTreeMap<ProviderId, ResolvedProviderSecrets>,
    global_env: Vec<ResolvedEnvVar>,
) -> Vec<OnboardingHarnessCandidate> {
    let base_env = LoginShellEnv::resolve_async().await;

    detect_onboarding_harnesses_with_env(
        harnesses,
        providers,
        secrets_by_provider,
        global_env,
        base_env,
    )
    .await
}

/// Same as `detect_onboarding_harnesses` with an explicit caller-supplied base environment
/// (used by deterministic tests).
pub async fn detect_onboarding_harnesses_with_env(
    harnesses: Arc<HarnessRegistry>,
    providers: Vec<ProviderConfig>,
    secrets_by_provider: BTreeMap<ProviderId, ResolvedProviderSecrets>,
    global_env: Vec<ResolvedEnvVar>,
    base_env: BTreeMap<String, String>,
) -> Vec<OnboardingHarnessCandidate> {
    let mut global_only_env = base_env.clone();
    let resolved_global = EffectiveProviderEnv::from_resolved_entries(&global_env);
    apply_resolved_env(&mut global_only_env, &resolved_global);

    let mut provider_envs = BTreeMap::new();

    for provider in &providers {
        let Some(harness) = harnesses.get(provider.ty()) else {
            continue;
        };

        let provider_secrets = secrets_by_provider
            .get(&provider.id)
            .cloned()
            .unwrap_or_default();

        let resolved_env = resolve_effective_provider_env_with_ops(
            provider,
            harness.config_ops(),
            &provider_secrets,
            &global_env,
        );

        let mut full_env = base_env.clone();
        apply_resolved_env(&mut full_env, &resolved_env);
        harness
            .config_ops()
            .apply_dir_env(&mut full_env, &provider.options);
        provider_envs.insert(provider.id.clone(), full_env);
    }

    let providers = Arc::new(providers);
    let global_only_env = Arc::new(global_only_env);
    let provider_envs = Arc::new(provider_envs);
    let mut handles = Vec::with_capacity(harnesses.len());

    for harness in harnesses.all() {
        let harness = Arc::clone(harness);
        let providers = Arc::clone(&providers);
        let global_only_env = Arc::clone(&global_only_env);
        let provider_envs = Arc::clone(&provider_envs);

        handles.push(tokio::spawn(async move {
            harness
                .probe()
                .detect_onboarding_candidates(&providers, &global_only_env, &provider_envs)
                .await
        }));
    }

    let mut raw_candidates = Vec::new();

    for handle in handles {
        if let Ok(mut batch) = handle.await {
            raw_candidates.append(&mut batch);
        }
    }

    let existing_order: HashMap<&ProviderId, usize> = providers
        .iter()
        .enumerate()
        .map(|(idx, provider)| (&provider.id, idx))
        .collect();

    let mut existing_candidates = Vec::new();
    let mut discovered_candidates = Vec::new();

    for candidate in raw_candidates {
        if candidate.existing_provider_id.is_some() {
            existing_candidates.push(candidate);
        } else {
            discovered_candidates.push(candidate);
        }
    }

    existing_candidates.sort_by_key(|candidate| {
        candidate
            .existing_provider_id
            .as_ref()
            .and_then(|id| existing_order.get(id).copied())
            .unwrap_or(usize::MAX)
    });

    existing_candidates.extend(discovered_candidates);

    existing_candidates
}
