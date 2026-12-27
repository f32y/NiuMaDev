//! CLI verification and onboarding discovery for DeepSeek Harness (DSH).

use std::collections::BTreeMap;

use futures::stream::{self, StreamExt};
use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::harness::{HarnessProbe, OnboardingDetectState, OnboardingHarnessCandidate};
use nmd_agent_core::time::now_ms;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::{HarnessType, ProviderStatus, ProviderStatusSnapshot};
use nmd_storage::provider::ProviderConfig;

use crate::dsh::config::{DshConfigOps, DshResolveError, resolve_dsh_command_launch};
use crate::dsh::descriptor::dsh_capabilities;
use crate::dsh::normalize::extract_pinned_dsh_package_version;
use crate::shared::probe_helpers::{
    MAX_CONCURRENT_ONBOARDING_PROBES, build_provider_probe_env, probe_resolved_cli_version,
};

pub(crate) struct DshProbe;

async fn verify_dsh_provider(
    provider: &ProviderConfig,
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

    let full_env = build_provider_probe_env(provider, &DshConfigOps, base_env, None);

    let launch = match resolve_dsh_command_launch(&provider.options.command, &full_env) {
        Ok(launch) => launch,
        Err(DshResolveError::EmptyCommand) => {
            return ProviderStatusSnapshot {
                provider_id: provider.id.clone(),
                status: ProviderStatus::Error,
                installed: false,
                resolved_path: None,
                version: None,
                checked_at_ms,
                error: Some("Command path cannot be empty".to_string()),
                discovered_models: None,
            };
        }
        Err(DshResolveError::ExecutableNotFound(executable)) => {
            return ProviderStatusSnapshot {
                provider_id: provider.id.clone(),
                status: ProviderStatus::NotFound,
                installed: false,
                resolved_path: None,
                version: None,
                checked_at_ms,
                error: Some(format!("Executable '{executable}' was not found in PATH")),
                discovered_models: None,
            };
        }
        Err(DshResolveError::NodeNotFoundForScript(script_path)) => {
            return ProviderStatusSnapshot {
                provider_id: provider.id.clone(),
                status: ProviderStatus::NotFound,
                installed: false,
                resolved_path: None,
                version: None,
                checked_at_ms,
                error: Some(format!(
                    "Node.js runtime ('node') was not found in PATH to run '{}'",
                    script_path.display()
                )),
                discovered_models: None,
            };
        }
    };

    let resolved_display = launch.resolved_target.to_string_lossy().into_owned();

    if launch.parsed.is_npx
        && let Some(pinned) = extract_pinned_dsh_package_version(&launch.parsed.prefix_args)
    {
        return ProviderStatusSnapshot {
            provider_id: provider.id.clone(),
            status: ProviderStatus::Ready,
            installed: true,
            resolved_path: Some(resolved_display),
            version: Some(pinned),
            checked_at_ms,
            error: None,
            discovered_models: None,
        };
    }

    let mut snap = probe_resolved_cli_version(
        &provider.id,
        launch.program,
        launch.leading_args,
        &full_env,
        dsh_capabilities().tolerates_version_probe_failure,
        checked_at_ms,
    )
    .await;

    if snap.resolved_path.is_some() {
        snap.resolved_path = Some(resolved_display);
    }

    snap
}

async fn detect_dsh_onboarding_candidate(
    provider: &ProviderConfig,
    base_env: &BTreeMap<String, String>,
    provider_envs: &BTreeMap<ProviderId, BTreeMap<String, String>>,
) -> OnboardingHarnessCandidate {
    let full_env = build_provider_probe_env(provider, &DshConfigOps, base_env, Some(provider_envs));

    let candidate_with = |detect_state, resolved_path, version| OnboardingHarnessCandidate {
        existing_provider_id: Some(provider.id.clone()),
        acp_preset_id: None,
        name: provider.name.clone(),
        icon: provider.icon.clone(),
        ty: provider.ty(),
        is_builtin: provider.is_builtin,
        detect_state,
        resolved_path,
        version,
        currently_enabled: Some(provider.enabled),
    };

    let Ok(launch) = resolve_dsh_command_launch(&provider.options.command, &full_env) else {
        return candidate_with(OnboardingDetectState::NotFound, None, None);
    };

    let resolved_display = launch.resolved_target.to_string_lossy().into_owned();

    if launch.parsed.is_npx {
        let version = extract_pinned_dsh_package_version(&launch.parsed.prefix_args);

        return candidate_with(
            OnboardingDetectState::AvailableViaPackageRunner {
                runner: launch.parsed.executable,
            },
            Some(resolved_display),
            version,
        );
    }

    let snap = probe_resolved_cli_version(
        &provider.id,
        launch.program,
        launch.leading_args,
        &full_env,
        dsh_capabilities().tolerates_version_probe_failure,
        now_ms(),
    )
    .await;

    let detect_state = if snap.installed && snap.status == ProviderStatus::Ready {
        OnboardingDetectState::Installed
    } else {
        OnboardingDetectState::NotFound
    };

    let resolved_path = snap.resolved_path.map(|_| resolved_display);

    candidate_with(detect_state, resolved_path, snap.version)
}

impl HarnessProbe for DshProbe {
    fn verify_provider<'a>(
        &'a self,
        provider: &'a ProviderConfig,
        base_env: &'a BTreeMap<String, String>,
        ignore_disabled: bool,
    ) -> BoxFuture<'a, ProviderStatusSnapshot> {
        Box::pin(verify_dsh_provider(provider, base_env, ignore_disabled))
    }

    fn detect_onboarding_candidates<'a>(
        &'a self,
        existing: &'a [ProviderConfig],
        base_env: &'a BTreeMap<String, String>,
        provider_envs: &'a BTreeMap<ProviderId, BTreeMap<String, String>>,
    ) -> BoxFuture<'a, Vec<OnboardingHarnessCandidate>> {
        Box::pin(async move {
            let futs: Vec<BoxFuture<'_, OnboardingHarnessCandidate>> = existing
                .iter()
                .filter(|p| p.ty() == HarnessType::Dsh)
                .map(|provider| {
                    Box::pin(detect_dsh_onboarding_candidate(
                        provider,
                        base_env,
                        provider_envs,
                    )) as BoxFuture<'_, OnboardingHarnessCandidate>
                })
                .collect();

            stream::iter(futs)
                .buffered(MAX_CONCURRENT_ONBOARDING_PROBES)
                .collect()
                .await
        })
    }
}
